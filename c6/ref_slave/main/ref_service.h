// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
// What the temporary C reference slave does above the link (#723): IDENT, the diag echo, the backlight channel, the
// credit and ack discipline, host-loss detection and the diag-channel test hooks. Pure: the clock, the transmitter and
// every hardware access come in through ref_ops_t, so a host test drives it with fakes. Temporary, deleted after C3.
//
// Payloads on the data channels (all wire formats here are the C6 reference's; #636 builds against them):
//   diag (1), host -> device, first byte is the op, the reply's first byte is op | 0x80:
//     0x01 ECHO <bytes>      reply 0x81 <the same bytes>
//     0x10 HOOK_MAJOR        the next HELLO_ACK body advertises major + 1     reply 0x90 <status>
//                            (the host's body check refuses it)
//     0x15 HOOK_MAJOR_HDR    the same, and the frame header's major byte too   reply 0x95 <status>
//                            (the host's foreign-major path answers)
//     0x11 HOOK_WITHHOLD <0|1> stop (1) or resume (0) granting credits on every   reply 0x91 <status>
//                            channel but diag (held ones are granted on resume)
//     0x12 HOOK_DUP_SEQ      the next reply payload frame is sent twice       reply 0x92 <status>
//     0x13 HOOK_SKIP_SEQ     the next reply payload frame skips one seq       reply 0x93 <status>
//     0x14 HOOK_CLEAR        every hook off                                   reply 0x94 <status>
//     anything else          reply 0xFF <op>
//     status 0 = done, 1 = bad argument.
//   backlight (2), host -> device:
//     0x01 SET <display%> <keyboard%>  (each 0..100; the 10-80 % clamp applies, 0 is off)
//     0x02 GET
//     reply op|0x80, <status>, <display% applied>, <keyboard% applied>; status 0 = ok, 1 = refused, 2 = read-back
//     unavailable (the percentages are 0xFF).
//   control (0): IDENT_REQ is answered with IDENT.
// A DUP_SEQ or SKIP_SEQ hook is armed before its own status reply is built, so that reply is the frame duplicated or
// skipped.
// After a transmit timeout (the host stopped reading for 2 s) the slave resets its SDIO counters (PKT_LEN, TOKEN1):
// the host must reset its own (essl_reset_cnt) on host interrupt 7 and send a fresh HELLO.
// An idle host must send a payload frame at least every 15 s (host-loss), a carrier will not do.
// The hooks exist only while a session is up (the diag channel needs one) and are cleared with every new session.
#pragma once

#include "link_ref.h"

#ifdef __cplusplus
extern "C" {
#endif

enum {
	REF_DIAG_ECHO = 0x01,
	REF_DIAG_HOOK_MAJOR = 0x10,
	REF_DIAG_HOOK_WITHHOLD = 0x11,
	REF_DIAG_HOOK_DUP_SEQ = 0x12,
	REF_DIAG_HOOK_SKIP_SEQ = 0x13,
	REF_DIAG_HOOK_CLEAR = 0x14,
	REF_DIAG_HOOK_MAJOR_HDR = 0x15,
	REF_BL_SET = 0x01,
	REF_BL_GET = 0x02,
	REF_REPLY_BIT = 0x80,
	REF_UNKNOWN_OP = 0xFF,
	REF_CHIP_ESP32C6 = 13, // esp_chip_model_t CHIP_ESP32C6
};

typedef struct {
	uint32_t (*heap_free)(void *ctx);
	uint32_t (*heap_min)(void *ctx);
	// Applies both percentages through the backlight driver's clamp; false when the LEDC refused
	bool     (*bl_set)(void *ctx, int display, int keyboard);
	// What the LEDC drives now; false when it cannot tell
	bool     (*bl_get)(void *ctx, uint8_t *display, uint8_t *keyboard);
	uint32_t (*random32)(void *ctx);
	// MD5 of the running image (what the C6 ROM reports over the app part); false when it cannot be read.
	// Called on the first IDENT_REQ only: hashing reads the whole image from flash.
	bool     (*image_md5)(void *ctx, uint8_t md5[16]);
	// Puts one frame on the wire; false when the host does not take it
	bool     (*tx)(void *ctx, uint8_t const *frame, size_t len);
	void     (*log)(void *ctx, char const *msg);
} ref_ops_t;

typedef struct {
	lr_config_t cfg;
	uint8_t     chip;
	uint32_t    host_loss_ms; // no valid frame for this long: the session is void, a fresh HELLO is required
} ref_config_t;

typedef struct {
	lr_link_t    link;
	ref_ops_t    ops;
	void        *ctx;
	ref_config_t cfg;
	uint32_t     last_rx_ms;
	bool         withhold, dup_next, skip_next;
	uint16_t     held[LR_CHANNELS]; // grants the withhold hook is holding back, per channel
	uint8_t      txbuf[LR_MAX_FRAME];
	uint8_t      scratch[LR_MAX_PAYLOAD]; // a reply payload under construction, kept off the task stack
	uint8_t      md5[16];
	bool         md5_valid;
	uint32_t     host_losses, tx_failures, tx_dropped;
} ref_service_t;

void ref_service_init(ref_service_t *s, ref_config_t const *cfg, ref_ops_t const *ops, void *ctx);

// One received frame (exactly the frame's bytes). Returns false when the link refused it (counted in s->link).
bool ref_service_rx(ref_service_t *s, uint8_t const *frame, size_t len, uint32_t now_ms);

// Call at least once a second: detects host loss; returns true on the call that declares it.
bool ref_service_tick(ref_service_t *s, uint32_t now_ms);

#ifdef __cplusplus
}
#endif
