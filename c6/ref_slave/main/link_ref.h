// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
// The C reference of the Lichen link protocol (#721), device (C6) end only. Written from shared/link/vectors/README.md
// and checked byte for byte against the golden vectors; it does not link or share code with the Rust crate. No I/O,
// no ESP-IDF: the caller hands in received frames and gets bytes to transmit in buffers it owns.
// Temporary: deleted after C3 (#723).
#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define LR_HEADER_LEN  22
#define LR_MAX_FRAME   1536
#define LR_MAX_PAYLOAD (LR_MAX_FRAME - LR_HEADER_LEN)
#define LR_MAJOR       1
#define LR_MINOR       0
#define LR_CHANNELS    7
#define LR_KNOWN_CAPS  ((1u << LR_CHANNELS) - 1)
#define LR_MIN_FRAME   128
#define LR_MAX_CREDIT  0x7FFF
#define LR_NONCE_RING  4
#define LR_MAX_CONTROL 40
// The smallest reply buffer lr_on_frame needs: a header and the largest control message
#define LR_REPLY_MIN   (LR_HEADER_LEN + LR_MAX_CONTROL)

enum { LR_CH_CONTROL, LR_CH_DIAG, LR_CH_BACKLIGHT, LR_CH_LORA, LR_CH_WIFI, LR_CH_HCI, LR_CH_IMAGE };

// Order and names are the wire contract of the vectors (Refusal in v3/link/src/frame.rs)
typedef enum {
	LR_OK = -1,
	LR_SHORT = 0,
	LR_OVERSIZE,
	LR_LENGTH_MISMATCH,
	LR_BAD_CRC,
	LR_VERSION,
	LR_BAD_FLAGS,
	LR_UNKNOWN_CHANNEL,
	LR_CHANNEL_OFF,
	LR_NOT_UP,
	LR_STALE_SESSION,
	LR_DUPLICATE,
	LR_GAP,
	LR_BAD_ACK,
	LR_CREDIT_OVERFLOW,
	LR_WINDOW_OVERFLOW,
	LR_BAD_CONTROL,
	LR_NOT_ALLOWED,
	LR_REPLY_BUFFER,
	LR_REFUSAL_COUNT,
} lr_refusal_t;

char const *lr_refusal_name(lr_refusal_t r);

uint32_t lr_crc32(uint32_t crc, uint8_t const *data, size_t len); // pass 0 to start; chain calls for several spans

typedef struct {
	uint8_t  major, minor, channel;
	uint16_t session;
	uint32_t seq, ack;
	uint16_t credit;
} lr_header_t;

typedef struct {
	lr_header_t    h;
	uint8_t const *payload;
	size_t         len;
} lr_frame_t;

// Stateless decode of exactly one frame; LR_OK or the first refusal in the documented order
lr_refusal_t lr_decode(uint8_t const *bytes, size_t len, lr_frame_t *out);
// Writes one frame, returns its length, 0 when the payload is too large or the buffer too small
size_t lr_encode(lr_header_t const *h, uint8_t const *payload, size_t len, uint8_t *out, size_t cap);
// Total frame length announced by a header (to trim block padding), 0 when it is shorter than a header or oversize
size_t lr_frame_len(uint8_t const *head, size_t len);

enum { LR_T_HELLO = 1, LR_T_HELLO_ACK, LR_T_REFUSE, LR_T_IDENT_REQ, LR_T_IDENT };
enum { LR_R_MAJOR = 1, LR_R_CAPS, LR_R_FRAME, LR_R_NONCE };

typedef struct {
	uint8_t  major, minor;
	uint32_t caps;
	uint16_t max_frame, window;
	uint16_t credits[LR_CHANNELS];
	uint32_t nonce, build_id;
} lr_hello_t;

typedef struct {
	uint8_t  chip, major, minor;
	uint32_t build_id;
	uint8_t  md5[16];
	uint32_t free_heap, min_heap;
} lr_ident_t;

typedef struct {
	uint8_t type;
	lr_hello_t hello;    // HELLO, HELLO_ACK
	uint32_t   echo;     // HELLO_ACK, REFUSE
	uint16_t   session;  // HELLO_ACK
	uint8_t    reason, major, minor; // REFUSE
	lr_ident_t ident;    // IDENT
} lr_control_t;

// Decodes exactly one message; false for an unknown type, a bad field or a trailing byte
bool   lr_control_decode(uint8_t const *p, size_t len, lr_control_t *out);
// Encodes into out, returns the length or 0 when cap is too small
size_t lr_control_encode(lr_control_t const *c, uint8_t *out, size_t cap);

typedef struct {
	uint32_t caps;     // capability bit n enables channel n; control must be set
	uint32_t required; // capabilities without which the device refuses
	uint16_t max_frame, window;
	uint16_t credits[LR_CHANNELS]; // buffers this end has for receiving, per channel
	uint32_t build_id;
} lr_config_t;

typedef enum { LR_DOWN, LR_UP } lr_state_t;

typedef struct {
	uint16_t tx_credit, tx_max, rx_sent, rx_pending, rx_max, tx_seen, rx_total;
} lr_chan_t;

typedef enum { LR_EV_UP, LR_EV_REFUSED, LR_EV_DATA, LR_EV_CONTROL, LR_EV_ACK } lr_event_t;

typedef struct {
	lr_event_t     event;
	size_t         reply;   // bytes of the reply buffer to transmit, 0 = none
	// UP
	uint32_t       caps;
	uint16_t       max_frame;
	uint8_t        peer_minor;
	bool           restarted;
	// REFUSED (always local on the device)
	uint8_t        reason;
	// DATA, CONTROL
	uint8_t        channel;
	uint8_t const *payload;
	size_t         payload_len;
	lr_control_t   control; // CONTROL: IDENT_REQ or IDENT
} lr_rx_t;

typedef struct {
	lr_config_t cfg;
	lr_state_t  state;
	uint16_t    session, last_session;
	uint32_t    caps;
	uint16_t    max_frame, tx_window;
	uint32_t    tx_next, tx_acked, rx_next, ack_out;
	uint32_t    nonce;
	uint32_t    recent[LR_NONCE_RING];
	uint8_t     recent_len, recent_pos;
	lr_chan_t   chans[LR_CHANNELS];
	// Test hooks (diag channel only, #723), consumed by the next HELLO_ACK: its body advertises major + hook_major_bump
	// (the host's body check refuses), and when hook_hdr_major is set the frame header's major byte is bumped too (a
	// real newer-major device; the host's foreign-major path answers)
	uint8_t     hook_major_bump;
	uint8_t     hook_hdr_major;
	uint32_t    refused[LR_REFUSAL_COUNT];
	uint32_t    up, down, rx_ok, tx_ok, blocked_credit, blocked_window;
} lr_link_t;

bool lr_config_usable(lr_config_t const *cfg);
void lr_link_init(lr_link_t *l, lr_config_t const *cfg);
// The device's nonce for the next HELLO_ACK; the caller refreshes it after each handshake
void lr_set_nonce(lr_link_t *l, uint32_t nonce);
// Host-loss hook (#638): the session is void until a new handshake; the last accepted nonce stays remembered
void lr_link_lost(lr_link_t *l);

// Feeds exactly one received frame. LR_OK fills rx (reply may hold bytes to transmit); any other value is the refusal,
// counted, with no state change.
lr_refusal_t lr_on_frame(lr_link_t *l, uint8_t const *bytes, size_t len, uint8_t *reply, size_t reply_cap, lr_rx_t *rx);

typedef enum { LR_SEND_OK, LR_SEND_NOT_UP, LR_SEND_CHANNEL_OFF, LR_SEND_EMPTY, LR_SEND_TOO_LARGE, LR_SEND_SMALL_BUFFER,
	       LR_SEND_BLOCK_CREDIT, LR_SEND_BLOCK_WINDOW, LR_SEND_NOTHING, LR_SEND_NOT_ALLOWED } lr_send_t;

// A payload frame on a channel: takes one credit, one window slot and one sequence number. On LR_SEND_OK *n is the length.
lr_send_t lr_send(lr_link_t *l, uint8_t ch, uint8_t const *payload, size_t len, uint8_t *out, size_t cap, size_t *n);
// IDENT on the control channel
lr_send_t lr_send_ident(lr_link_t *l, lr_ident_t const *id, uint8_t *out, size_t cap, size_t *n);
// An empty frame carrying the ack and the channel's pending grants; LR_SEND_NOTHING when there is none
lr_send_t lr_carrier(lr_link_t *l, uint8_t ch, uint8_t *out, size_t cap, size_t *n);
// n more buffers are free on ch: promised to the peer with the next frame; false above the announced maximum
bool lr_grant(lr_link_t *l, uint8_t ch, uint16_t n);
// True when a carrier would tell the peer something
bool lr_needs_carrier(lr_link_t const *l);
// Test hook (#723): skip one sequence number, so the next payload frame shows a gap to the host
void lr_hook_skip_seq(lr_link_t *l);

#ifdef __cplusplus
}
#endif
