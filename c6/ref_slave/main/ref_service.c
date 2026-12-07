// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
#include "ref_service.h"

#include <string.h>

static void log_msg(ref_service_t *s, char const *msg)
{
	if (s->ops.log) {
		s->ops.log(s->ctx, msg);
	}
}

static void clear_hooks(ref_service_t *s)
{
	s->withhold = s->dup_next = s->skip_next = false;
	memset(s->held, 0, sizeof s->held);
	s->link.hook_major_bump = 0;
	s->link.hook_hdr_major = 0;
}

void ref_service_init(ref_service_t *s, ref_config_t const *cfg, ref_ops_t const *ops, void *ctx)
{
	memset(s, 0, sizeof *s);
	s->cfg = *cfg;
	s->ops = *ops;
	s->ctx = ctx;
	lr_link_init(&s->link, &cfg->cfg);
	lr_set_nonce(&s->link, ops->random32(ctx));
}

// Transmits txbuf[0..n); a refused transmit means the host stopped reading, so the session is void
static bool transmit(ref_service_t *s, size_t n)
{
	if (s->ops.tx(s->ctx, s->txbuf, n)) {
		return true;
	}
	s->tx_failures++;
	lr_link_lost(&s->link);
	clear_hooks(s);
	log_msg(s, "tx failed: link down, a fresh HELLO is required");
	return false;
}

// A payload frame on ch. The hooks act here: skip bumps the sequence number first, dup sends the frame twice.
static void send_payload(ref_service_t *s, uint8_t ch, uint8_t const *payload, size_t len)
{
	size_t n = 0;
	if (s->skip_next) {
		lr_hook_skip_seq(&s->link);
		s->skip_next = false;
	}
	lr_send_t const r = lr_send(&s->link, ch, payload, len, s->txbuf, sizeof s->txbuf, &n);
	if (r != LR_SEND_OK) {
		s->tx_dropped++; // no credit or window from the host, or too large: the reply is lost, the link stays as it is
		return;
	}
	if (transmit(s, n) && s->dup_next) {
		s->dup_next = false;
		transmit(s, n);
	}
}

static void send_ident(ref_service_t *s)
{
	lr_ident_t id = { .chip = s->cfg.chip, .major = LR_MAJOR, .minor = LR_MINOR, .build_id = s->cfg.cfg.build_id,
			  .free_heap = s->ops.heap_free(s->ctx), .min_heap = s->ops.heap_min(s->ctx) };
	if (!s->md5_valid) {
		s->md5_valid = s->ops.image_md5(s->ctx, s->md5);
		if (!s->md5_valid) {
			log_msg(s, "image MD5 unavailable, IDENT carries zeros");
			memset(s->md5, 0, sizeof s->md5);
		}
	}
	memcpy(id.md5, s->md5, sizeof id.md5);
	size_t n = 0;
	if (lr_send_ident(&s->link, &id, s->txbuf, sizeof s->txbuf, &n) != LR_SEND_OK) {
		s->tx_dropped++;
		return;
	}
	transmit(s, n);
}

// The withhold hook ended: promise the held buffers back and tell the host
static void release_held(ref_service_t *s)
{
	for (uint8_t ch = 0; ch < LR_CHANNELS; ch++) {
		if (s->held[ch]) {
			lr_grant(&s->link, ch, s->held[ch]);
			s->held[ch] = 0;
		}
	}
	for (uint8_t ch = 0; ch < LR_CHANNELS; ch++) {
		size_t n = 0;
		if (lr_carrier(&s->link, ch, s->txbuf, sizeof s->txbuf, &n) == LR_SEND_OK && !transmit(s, n)) {
			return;
		}
	}
}

static void diag(ref_service_t *s, uint8_t const *p, size_t len)
{
	uint8_t *const reply = s->scratch;
	uint8_t const op = p[0];
	if (op == REF_DIAG_ECHO) {
		reply[0] = op | REF_REPLY_BIT;
		memcpy(reply + 1, p + 1, len - 1);
		send_payload(s, LR_CH_DIAG, reply, len);
		return;
	}
	uint8_t status = 0;
	bool const no_arg = op == REF_DIAG_HOOK_MAJOR || op == REF_DIAG_HOOK_MAJOR_HDR || op == REF_DIAG_HOOK_DUP_SEQ ||
			    op == REF_DIAG_HOOK_SKIP_SEQ || op == REF_DIAG_HOOK_CLEAR;
	if (no_arg && len != 1) {
		// a hook with stray bytes is a malformed request: no effect, status 1
		reply[0] = op | REF_REPLY_BIT;
		reply[1] = 1;
		send_payload(s, LR_CH_DIAG, reply, 2);
		return;
	}
	switch (op) {
	case REF_DIAG_HOOK_MAJOR:
	case REF_DIAG_HOOK_MAJOR_HDR:
		s->link.hook_major_bump = 1;
		s->link.hook_hdr_major = op == REF_DIAG_HOOK_MAJOR_HDR;
		break;
	case REF_DIAG_HOOK_WITHHOLD:
		if (len == 2 && p[1] <= 1) {
			s->withhold = p[1] == 1;
			if (!s->withhold) {
				release_held(s);
			}
		} else {
			status = 1;
		}
		break;
	case REF_DIAG_HOOK_DUP_SEQ:
		s->dup_next = true;
		break;
	case REF_DIAG_HOOK_SKIP_SEQ:
		s->skip_next = true;
		break;
	case REF_DIAG_HOOK_CLEAR:
		s->withhold = false;
		release_held(s);
		clear_hooks(s);
		break;
	default:
		reply[0] = REF_UNKNOWN_OP;
		reply[1] = op;
		send_payload(s, LR_CH_DIAG, reply, 2);
		return;
	}
	reply[0] = op | REF_REPLY_BIT;
	reply[1] = status;
	send_payload(s, LR_CH_DIAG, reply, 2);
}

// The applied levels are read back after the set, so the reply is what the LEDC drives, not what was asked
static void backlight(ref_service_t *s, uint8_t const *p, size_t len)
{
	uint8_t status = 0, d = 0xFF, k = 0xFF;
	if (p[0] == REF_BL_SET && len == 3 && p[1] <= 100 && p[2] <= 100) {
		status = s->ops.bl_set(s->ctx, p[1], p[2]) ? 0 : 1;
	} else if (p[0] == REF_BL_GET && len == 1) {
		status = 0;
	} else {
		uint8_t const bad[2] = { REF_UNKNOWN_OP, p[0] };
		send_payload(s, LR_CH_BACKLIGHT, bad, 2);
		return;
	}
	if (status == 0 && !s->ops.bl_get(s->ctx, &d, &k)) {
		status = 2;
		d = k = 0xFF;
	}
	uint8_t const reply[4] = { (uint8_t)(p[0] | REF_REPLY_BIT), status, d, k };
	send_payload(s, LR_CH_BACKLIGHT, reply, sizeof reply);
}

// The frame's buffer is free again after handling: grant it back (unless the withhold hook is on), then make sure
// the ack and the grant reach the host even when no reply carried them
static void settle(ref_service_t *s, uint8_t ch)
{
	if (lr_needs_carrier(&s->link)) {
		size_t n = 0;
		if (lr_carrier(&s->link, ch, s->txbuf, sizeof s->txbuf, &n) == LR_SEND_OK) {
			transmit(s, n);
		}
	}
}

static void on_payload(ref_service_t *s, lr_rx_t const *rx)
{
	// Grant first: a reply built next then carries the grant in its credit field, so no extra carrier is needed.
	// The withhold hook holds the grant back on every channel but diag, so the hooks stay reachable.
	if (s->withhold && rx->channel != LR_CH_DIAG) {
		s->held[rx->channel]++;
	} else {
		lr_grant(&s->link, rx->channel, 1);
	}
	if (rx->event == LR_EV_CONTROL) {
		if (rx->control.type == LR_T_IDENT_REQ) {
			send_ident(s);
		}
	} else if (rx->channel == LR_CH_DIAG && rx->payload_len >= 1) {
		diag(s, rx->payload, rx->payload_len);
	} else if (rx->channel == LR_CH_BACKLIGHT && rx->payload_len >= 1) {
		backlight(s, rx->payload, rx->payload_len);
	}
	settle(s, rx->channel);
}

bool ref_service_rx(ref_service_t *s, uint8_t const *frame, size_t len, uint32_t now_ms)
{
	lr_rx_t rx;
	// the handshake reply is built straight into txbuf; payload events point into the caller's frame
	if (lr_on_frame(&s->link, frame, len, s->txbuf, sizeof s->txbuf, &rx) != LR_OK) {
		return false;
	}
	if (rx.reply && !transmit(s, rx.reply)) {
		return true;
	}
	if (rx.event == LR_EV_REFUSED) {
		return true; // a refused HELLO is not a sign of life of the session
	}
	s->last_rx_ms = now_ms;
	if (rx.event == LR_EV_UP) {
		clear_hooks(s); // a hook set in the old session does not carry into the new one
		lr_set_nonce(&s->link, s->ops.random32(s->ctx)); // the next HELLO_ACK uses a fresh device nonce
		log_msg(s, "link up");
	} else if (rx.event != LR_EV_ACK) {
		on_payload(s, &rx);
	}
	return true;
}

bool ref_service_tick(ref_service_t *s, uint32_t now_ms)
{
	if (s->link.state != LR_UP || (uint32_t)(now_ms - s->last_rx_ms) < s->cfg.host_loss_ms) {
		return false;
	}
	lr_link_lost(&s->link);
	clear_hooks(s);
	s->host_losses++;
	log_msg(s, "host lost: no valid frame, a fresh HELLO is required");
	return true;
}
