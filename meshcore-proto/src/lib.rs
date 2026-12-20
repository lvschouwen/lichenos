//! MeshCore wire protocol, host-testable and `no_std` (#878): the packet header and path codec, the group datagram
//! (GRP_TXT / GRP_DATA) encryption with AES-128 and the 2-byte HMAC, the signed ADVERT, and the seen-table that stops a
//! flood, the flood scope (region key and transport code, `scope`), the TRACE packet (`trace`) and the read-only remote admin of a
//! repeater (`admin`: login, status, telemetry, neighbours). The oracle is the MeshCore C++ source (MIT, Scott
//! Powell / rippleradios): `src/Packet.cpp`, `src/Utils.cpp`, `src/Mesh.cpp` and `src/helpers/TransportKeyStore.cpp` and
//! `examples/simple_repeater/MyMesh.cpp` of meshcore-fw (and the CayenneLPP library it uses for telemetry), and `tests/vectors.txt` holds what that code printed for fixed inputs (`tests/gen_vectors.cpp`,
//! `tests/gen_scope.cpp`, `tests/gen_trace.cpp` and `tests/gen_admin.cpp` make it).
//! Attribution is in the repository NOTICE. Nothing here touches a radio or allocates; the app and the radio service
//! (#637, #638) build on it.
#![no_std]

pub mod admin;
pub mod advert;
pub mod group;
pub mod packet;
pub mod scope;
pub mod seen;
pub mod trace;

pub const PUB_KEY_SIZE: usize = 32;
pub const SIGNATURE_SIZE: usize = 64;
pub const CIPHER_KEY_SIZE: usize = 16;
pub const CIPHER_BLOCK_SIZE: usize = 16;
pub const CIPHER_MAC_SIZE: usize = 2;
pub const PATH_HASH_SIZE: usize = 1;
pub const MAX_PACKET_PAYLOAD: usize = 184;
pub const MAX_PATH_SIZE: usize = 64;
pub const MAX_TRANS_UNIT: usize = 255;
pub const MAX_HASH_SIZE: usize = 8;
pub const MAX_ADVERT_DATA_SIZE: usize = 32;
/// The most blob a GRP_DATA carries: payload, minus the channel hash byte, the MAC and one block of padding, minus the
/// 3-byte data header (`MAX_GROUP_DATA_LENGTH` of the firmware).
pub const MAX_GROUP_DATA_LENGTH: usize = MAX_PACKET_PAYLOAD - CIPHER_BLOCK_SIZE - 3;
