//! The service protocols (#624): ids, versions and payloads. An app reaches a service through SVC_CONNECT(id), which
//! the kernel grants only where the app's manifest names it (deny by default), and talks to it in `msg` messages
//! over IPC_CALL. Each service's protocol has its own version, carried in every header; a server answers a version
//! it does not speak with ENOTSUP and never guesses.
//!
//! Ops are numbered from 1 per service; a reply carries its request's op. Numbers are never reused: a removed op
//! leaves a hole, a changed layout is a new op or a new protocol version.
pub mod audio;
pub mod blk;
pub mod display;
pub mod echo;
pub mod entropy;
pub mod fs;
pub mod gfx;
pub mod glyphs;
pub mod input;
pub mod lora;
pub mod net;
pub mod netlink;
pub mod notice;
pub mod pkginstall;
pub mod proc;
pub mod rng;
pub mod secret;
pub mod sensor;
pub mod sndout;
pub mod system;
pub mod updater;

/// Service ids (the header's `service`, SVC_CONNECT's a0). 0 is never a service.
///
/// A new service through which an app gets something without a capability belongs in `manifest::UNGATED_SERVICES`, or
/// an install grants it without saying so (#968).
pub mod id {
    pub const SYSTEM: u16 = 1;
    pub const PROC: u16 = 2;
    pub const FS: u16 = 3;
    pub const GFX: u16 = 4;
    pub const INPUT: u16 = 5;
    /// The kernel's echo test service (#625): reachable only with its `services` bit, which no builtin grant has.
    pub const ECHO: u16 = 6;
    /// The kernel's display side, served to the gfx system process only (#790): no app manifest can name it.
    pub const DISPLAY: u16 = 7;
    /// The kernel's block side (the SD card), served to the fs system process only (#630): no app manifest can name it.
    pub const BLK: u16 = 8;
    /// The kernel's hardware noise source, served to the rng system process only (#773): no app manifest can name it.
    pub const ENTROPY: u16 = 9;
    /// The rng system process (#773): random bytes for apps (`svc::rng`, SDK `random`). The kernel also knows its pid, to
    /// let it (and only it) reach `ENTROPY`.
    pub const RNG: u16 = 10;
    /// The net system process (#770): TCP and UDP sockets and DNS over IPv4 and IPv6 (`svc::net`, SDK `net`). Ops need
    /// `cap::NET` (`manifest::op_needs`); incoming sockets also `cap::NET_LISTEN`.
    pub const NET: u16 = 11;
    /// The audio system process (#874): sound for the app in front (`svc::audio`, SDK `audio`). Needs no capability, and is
    /// not in `manifest::UNGATED_SERVICES`: like the screen it works only for the app the person is looking at.
    pub const AUDIO: u16 = 12;
    /// The kernel's Ethernet frame side (link channel 7), served to the net system process only (#770): no app manifest can
    /// name it.
    pub const NETLINK: u16 = 13;
    /// The app secret service (#772): per-app credentials, session only (`svc::secret`, SDK `secret`). Ops need
    /// `cap::APP_SECRETS` (`manifest::op_needs`).
    pub const SECRET: u16 = 14;
    /// The sensor service (#771): typed environment and motion readings, served by the kernel, which keeps the I2C bus
    /// (`svc::sensor`, SDK `sensor`).
    pub const SENSOR: u16 = 15;
    /// The radio service (#637): MeshCore frames to and from the LoRa radio over the link (`svc::lora`, SDK `lora`). `TX`
    /// needs `cap::LORA`, choosing the preset `cap::LORA_CONFIG`, a band sweep `cap::LORA_SWEEP` (`manifest::op_needs`, all inside the SD ceiling); the C6 enforces the airtime policy.
    pub const LORA: u16 = 16;
    /// The kernel's sound output, served to the audio system process only (#874): no app manifest can name it.
    pub const SNDOUT: u16 = 17;
    /// Bench-only (#782): the service id of the `rogue-svc` stand-in, outside every real role so that #630's fs, gfx or
    /// net can never collide with it. It has no protocol (no `versions` entry) and no `services` manifest bit, so no
    /// client can connect to it; the table, not a manifest, is what binds it. Never use it in a prod table.
    pub const TEST: u16 = 31;
}

/// The protocol versions (min, cur) this ABI defines for service `service`, or None for an unknown id. A server speaks
/// every version in the range (`msg::Payload`); ABI_QUERY(SERVICE_VERSION) reports it as `msg::service_versions`.
pub const fn versions(service: u16) -> Option<(u8, u8)> {
    match service {
        id::SYSTEM => Some((system::VERSION_MIN, system::VERSION)),
        id::PROC => Some((proc::VERSION_MIN, proc::VERSION)),
        id::FS => Some((fs::VERSION_MIN, fs::VERSION)),
        id::GFX => Some((gfx::VERSION_MIN, gfx::VERSION)),
        id::INPUT => Some((input::VERSION_MIN, input::VERSION)),
        id::ECHO => Some((echo::VERSION, echo::VERSION)),
        id::DISPLAY => Some((display::VERSION_MIN, display::VERSION)),
        id::BLK => Some((blk::VERSION_MIN, blk::VERSION)),
        id::ENTROPY => Some((entropy::VERSION_MIN, entropy::VERSION)),
        id::RNG => Some((rng::VERSION_MIN, rng::VERSION)),
        id::NET => Some((net::VERSION_MIN, net::VERSION)),
        id::AUDIO => Some((audio::VERSION_MIN, audio::VERSION)),
        id::NETLINK => Some((netlink::VERSION_MIN, netlink::VERSION)),
        id::SECRET => Some((secret::VERSION_MIN, secret::VERSION)),
        id::SENSOR => Some((sensor::VERSION_MIN, sensor::VERSION)),
        id::LORA => Some((lora::VERSION_MIN, lora::VERSION)),
        id::SNDOUT => Some((sndout::VERSION_MIN, sndout::VERSION)),
        _ => None,
    }
}

/// Implements `msg::Payload` for a service enum at a single protocol version: the service, version and kind
/// constants plus `op`, `put` and `get` delegated to the enum's own `op_of`, `put_body` and `get_body`.
macro_rules! payload {
    ($ty:ident<'a>, $svc:expr, $min:expr, $ver:expr, $kind:expr) => {
        $crate::svc::payload!(@impl $ty<'a>, $svc, $min, $ver, $kind);
    };
    ($ty:ident, $svc:expr, $min:expr, $ver:expr, $kind:expr) => {
        $crate::svc::payload!(@impl $ty, $svc, $min, $ver, $kind);
    };
    (@impl $ty:ty, $svc:expr, $min:expr, $ver:expr, $kind:expr) => {
        const _: () = assert!($min == $ver, "a body that spans versions implements Payload by hand");
        // Every service is at its first version (min == cur), so the bodies do not branch on it yet; a service that
        // moves to v2 implements `put`/`get` with the version itself.
        impl<'a> $crate::msg::Payload<'a> for $ty {
            const SERVICE: u16 = $svc;
            const VERSION_MIN: u8 = $min;
            const VERSION: u8 = $ver;
            const KIND: $crate::msg::Kind = $kind;
            // The SDK inlines a call into the method that names its request; the op is known there, and what is left of
            // the bodies below is that op's (#973). The client's half of system, fs, gfx and pkginstall (`op_of` and
            // `put_body` of a request, `get_body` of a reply) has the hint too; in the other services it saves nothing.
            #[inline(always)]
            fn op(&self) -> u16 {
                self.op_of()
            }
            #[inline(always)]
            fn put(&self, _version: u8, w: &mut $crate::wire::Writer) -> $crate::wire::WireResult<()> {
                self.put_body(w)
            }
            #[inline(always)]
            fn get(op: u16, _version: u8, r: &mut $crate::wire::Reader<'a>) -> $crate::wire::WireResult<Self> {
                Self::get_body(op, r)
            }
        }
    };
}
pub(crate) use payload;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_distinct_and_versioned() {
        let ids = [
            id::SYSTEM,
            id::PROC,
            id::FS,
            id::GFX,
            id::INPUT,
            id::ECHO,
            id::DISPLAY,
            id::BLK,
            id::ENTROPY,
            id::RNG,
            id::NET,
            id::AUDIO,
            id::SECRET,
            id::NETLINK,
            id::SENSOR,
            id::LORA,
            id::SNDOUT,
        ];
        for (i, a) in ids.iter().enumerate() {
            assert!(*a != 0 && versions(*a).is_some_and(|(min, cur)| min > 0 && min <= cur));
            assert!(ids[i + 1..].iter().all(|b| b != a));
        }
        assert_eq!(versions(0), None);
        assert_eq!(versions(18), None);
        // the bench id is no real role: no protocol, and below the 32 bits of a services mask
        assert!(ids.iter().all(|&r| r != id::TEST) && id::TEST < 32 && versions(id::TEST).is_none());
    }

    /// The registry of service ids: a clash between branches (two services claiming one number) fails here, before a
    /// merge. Reserved numbers are listed with their holder; 14 is the secret service (#866).
    #[test]
    fn the_id_registry_is_unique_and_the_reserved_numbers_hold() {
        let table: [(u16, &str); 17] = [
            (id::SYSTEM, "system"),
            (id::PROC, "proc"),
            (id::FS, "fs"),
            (id::GFX, "gfx"),
            (id::INPUT, "input"),
            (id::ECHO, "echo"),
            (id::DISPLAY, "display"),
            (id::BLK, "blk"),
            (id::ENTROPY, "entropy"),
            (id::RNG, "rng"),
            (id::NET, "net"),
            (id::AUDIO, "audio"),
            (id::NETLINK, "netlink"),
            (id::SECRET, "secret"),
            (id::SENSOR, "sensor"),
            (id::LORA, "lora"),
            (id::SNDOUT, "sndout"),
        ];
        for (i, (a, an)) in table.iter().enumerate() {
            assert!(table[i + 1..].iter().all(|(b, _)| b != a), "service id {a} ({an}) is used twice");
            assert!(*a < 32, "{an}: ids are bits of a 32-bit services mask");
        }
        let held = |n: u16| table.iter().find(|(i, _)| *i == n).map(|(_, name)| *name);
        assert_eq!(held(6), Some("echo"));
        assert_eq!(held(11), Some("net"));
        assert_eq!(held(12), Some("audio"));
        assert_eq!(held(13), Some("netlink"));
        assert_eq!(held(14), Some("secret"));
        assert_eq!(held(15), Some("sensor"));
        assert_eq!(held(16), Some("lora"));
        assert_eq!(held(17), Some("sndout"));
        assert_eq!(held(31), None, "31 is the bench-only TEST id");
        assert_eq!(id::TEST, 31);
    }
}
