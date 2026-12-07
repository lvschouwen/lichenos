// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
#include "link_ref.h"

#include <string.h>

static char const *const refusal_names[LR_REFUSAL_COUNT] = {
	"Short",      "Oversize",       "LengthMismatch", "BadCrc",     "Version",      "BadFlags",
	"UnknownChannel", "ChannelOff", "NotUp",          "StaleSession", "Duplicate",  "Gap",
	"BadAck",     "CreditOverflow", "WindowOverflow", "BadControl", "NotAllowed",   "ReplyBuffer",
};

char const *lr_refusal_name(lr_refusal_t r)
{
	return (r >= 0 && r < LR_REFUSAL_COUNT) ? refusal_names[r] : "?";
}

// IEEE 802.3, reflected, polynomial 0xEDB88320; bitwise because a frame is at most 1.5 KB and the table would cost RAM
uint32_t lr_crc32(uint32_t crc, uint8_t const *data, size_t len)
{
	crc = ~crc;
	for (size_t i = 0; i < len; i++) {
		crc ^= data[i];
		for (int k = 0; k < 8; k++) {
			crc = (crc & 1u) ? (crc >> 1) ^ 0xEDB88320u : crc >> 1;
		}
	}
	return ~crc;
}

static uint16_t get16(uint8_t const *p)
{
	return (uint16_t)(p[0] | (p[1] << 8));
}

static uint32_t get32(uint8_t const *p)
{
	return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static void put16(uint8_t *p, uint16_t v)
{
	p[0] = (uint8_t)v;
	p[1] = (uint8_t)(v >> 8);
}

static void put32(uint8_t *p, uint32_t v)
{
	p[0] = (uint8_t)v;
	p[1] = (uint8_t)(v >> 8);
	p[2] = (uint8_t)(v >> 16);
	p[3] = (uint8_t)(v >> 24);
}

lr_refusal_t lr_decode(uint8_t const *b, size_t len, lr_frame_t *out)
{
	if (len < LR_HEADER_LEN) {
		return LR_SHORT;
	}
	size_t const plen = get16(b + 4);
	if (plen > LR_MAX_PAYLOAD) {
		return LR_OVERSIZE;
	}
	if (len - LR_HEADER_LEN != plen) {
		return LR_LENGTH_MISMATCH;
	}
	if (lr_crc32(lr_crc32(0, b, 18), b + LR_HEADER_LEN, plen) != get32(b + 18)) {
		return LR_BAD_CRC;
	}
	if (b[0] != LR_MAJOR) {
		return LR_VERSION;
	}
	if (b[3] != 0) {
		return LR_BAD_FLAGS;
	}
	if (b[2] >= LR_CHANNELS) {
		return LR_UNKNOWN_CHANNEL;
	}
	out->h = (lr_header_t){ .major = b[0], .minor = b[1], .channel = b[2], .session = get16(b + 6),
				.seq = get32(b + 8), .ack = get32(b + 12), .credit = get16(b + 16) };
	out->payload = b + LR_HEADER_LEN;
	out->len = plen;
	return LR_OK;
}

size_t lr_encode(lr_header_t const *h, uint8_t const *payload, size_t len, uint8_t *out, size_t cap)
{
	if (len > LR_MAX_PAYLOAD || cap < LR_HEADER_LEN + len) {
		return 0;
	}
	out[0] = h->major;
	out[1] = h->minor;
	out[2] = h->channel;
	out[3] = 0;
	put16(out + 4, (uint16_t)len);
	put16(out + 6, h->session);
	put32(out + 8, h->seq);
	put32(out + 12, h->ack);
	put16(out + 16, h->credit);
	if (len) {
		memmove(out + LR_HEADER_LEN, payload, len);
	}
	put32(out + 18, lr_crc32(lr_crc32(0, out, 18), out + LR_HEADER_LEN, len));
	return LR_HEADER_LEN + len;
}

size_t lr_frame_len(uint8_t const *head, size_t len)
{
	if (len < LR_HEADER_LEN) {
		return 0;
	}
	size_t const plen = get16(head + 4);
	return plen > LR_MAX_PAYLOAD ? 0 : LR_HEADER_LEN + plen;
}

// ---- control messages ----

static uint8_t *put_hello(uint8_t *p, lr_hello_t const *h)
{
	*p++ = h->major;
	*p++ = h->minor;
	put32(p, h->caps);
	p += 4;
	put16(p, h->max_frame);
	p += 2;
	put16(p, h->window);
	p += 2;
	for (int i = 0; i < LR_CHANNELS; i++, p += 2) {
		put16(p, h->credits[i]);
	}
	put32(p, h->nonce);
	put32(p + 4, h->build_id);
	return p + 8;
}

static uint8_t const *get_hello(uint8_t const *p, lr_hello_t *h)
{
	h->major = *p++;
	h->minor = *p++;
	h->caps = get32(p);
	p += 4;
	h->max_frame = get16(p);
	p += 2;
	h->window = get16(p);
	p += 2;
	for (int i = 0; i < LR_CHANNELS; i++, p += 2) {
		h->credits[i] = get16(p);
	}
	h->nonce = get32(p);
	h->build_id = get32(p + 4);
	return p + 8;
}

// Body sizes after the type byte
enum { HELLO_BODY = 32, ACK_BODY = HELLO_BODY + 6, REFUSE_BODY = 7, IDENT_BODY = 31 };

static bool decode_body(lr_control_t *c, uint8_t const *p, size_t n)
{
	switch (c->type) {
	case LR_T_HELLO:
		if (n != HELLO_BODY) {
			return false;
		}
		get_hello(p, &c->hello);
		return true;
	case LR_T_HELLO_ACK:
		if (n != ACK_BODY) {
			return false;
		}
		p = get_hello(p, &c->hello);
		c->echo = get32(p);
		c->session = get16(p + 4);
		return true;
	case LR_T_REFUSE:
		if (n != REFUSE_BODY || p[0] < LR_R_MAJOR || p[0] > LR_R_NONCE) {
			return false;
		}
		c->reason = p[0];
		c->major = p[1];
		c->minor = p[2];
		c->echo = get32(p + 3);
		return true;
	case LR_T_IDENT_REQ:
		return n == 0;
	case LR_T_IDENT:
		if (n != IDENT_BODY) {
			return false;
		}
		c->ident.chip = p[0];
		c->ident.major = p[1];
		c->ident.minor = p[2];
		c->ident.build_id = get32(p + 3);
		memcpy(c->ident.md5, p + 7, 16);
		c->ident.free_heap = get32(p + 23);
		c->ident.min_heap = get32(p + 27);
		return true;
	default:
		return false;
	}
}

bool lr_control_decode(uint8_t const *p, size_t len, lr_control_t *out)
{
	if (len < 1) {
		return false;
	}
	memset(out, 0, sizeof *out);
	out->type = p[0];
	return decode_body(out, p + 1, len - 1);
}

size_t lr_control_encode(lr_control_t const *c, uint8_t *out, size_t cap)
{
	if (cap < LR_MAX_CONTROL) {
		return 0;
	}
	out[0] = c->type;
	uint8_t *p = out + 1;
	switch (c->type) {
	case LR_T_HELLO:
		return (size_t)(put_hello(p, &c->hello) - out);
	case LR_T_HELLO_ACK:
		p = put_hello(p, &c->hello);
		put32(p, c->echo);
		put16(p + 4, c->session);
		return (size_t)(p + 6 - out);
	case LR_T_REFUSE:
		p[0] = c->reason;
		p[1] = c->major;
		p[2] = c->minor;
		put32(p + 3, c->echo);
		return 8;
	case LR_T_IDENT_REQ:
		return 1;
	case LR_T_IDENT:
		p[0] = c->ident.chip;
		p[1] = c->ident.major;
		p[2] = c->ident.minor;
		put32(p + 3, c->ident.build_id);
		memcpy(p + 7, c->ident.md5, 16);
		put32(p + 23, c->ident.free_heap);
		put32(p + 27, c->ident.min_heap);
		return 32;
	default:
		return 0;
	}
}

// ---- the link ----

static bool credits_ok(uint16_t const *c)
{
	for (int i = 0; i < LR_CHANNELS; i++) {
		if (c[i] > LR_MAX_CREDIT) {
			return false;
		}
	}
	return true;
}

bool lr_config_usable(lr_config_t const *c)
{
	return c->max_frame >= LR_MIN_FRAME && c->max_frame <= LR_MAX_FRAME && c->window >= 1 && c->credits[0] >= 1 &&
	       credits_ok(c->credits) && (c->caps & 1u);
}

void lr_link_init(lr_link_t *l, lr_config_t const *cfg)
{
	memset(l, 0, sizeof *l);
	l->cfg = *cfg;
}

void lr_set_nonce(lr_link_t *l, uint32_t nonce)
{
	l->nonce = nonce;
}

void lr_link_lost(lr_link_t *l)
{
	if (l->state != LR_DOWN) {
		l->down++;
	}
	l->state = LR_DOWN;
	l->session = 0;
	l->caps = 0;
}

static bool seen_nonce(lr_link_t const *l, uint32_t n)
{
	for (int i = 0; i < l->recent_len; i++) {
		if (l->recent[i] == n) {
			return true;
		}
	}
	return false;
}

static void remember_nonce(lr_link_t *l, uint32_t n)
{
	l->recent[l->recent_pos] = n;
	l->recent_pos = (uint8_t)((l->recent_pos + 1) % LR_NONCE_RING);
	if (l->recent_len < LR_NONCE_RING) {
		l->recent_len++;
	}
}

// The tag the device picks: never 0 (the handshake session) and never the previous session's
static uint16_t session_tag(uint32_t host_nonce, uint32_t device_nonce, uint16_t previous)
{
	uint32_t const x = host_nonce ^ ((device_nonce << 13) | (device_nonce >> 19));
	uint16_t t = (uint16_t)((x >> 16) ^ (x & 0xFFFF));
	if (t == 0) {
		t = 1;
	}
	if (t == previous) {
		t = (uint16_t)(t + 1);
		if (t == 0) {
			t = 1;
		}
	}
	return t;
}

static void masked(uint16_t *dst, uint16_t const *src, uint32_t caps)
{
	for (int i = 0; i < LR_CHANNELS; i++) {
		dst[i] = (caps >> i) & 1u ? src[i] : 0;
	}
}

static lr_header_t header(lr_link_t const *l, uint8_t ch, uint32_t seq, uint32_t ack, uint16_t credit)
{
	return (lr_header_t){ .major = LR_MAJOR, .minor = LR_MINOR, .channel = ch, .session = l->session,
			      .seq = seq, .ack = ack, .credit = credit };
}

// A session-0 frame carrying c; 0 when the buffer is too small
static size_t handshake_frame(lr_control_t const *c, uint8_t hdr_major, uint8_t *out, size_t cap)
{
	uint8_t body[LR_MAX_CONTROL];
	size_t const n = lr_control_encode(c, body, sizeof body);
	lr_header_t const h = { .major = hdr_major, .minor = LR_MINOR, .channel = LR_CH_CONTROL };
	return n ? lr_encode(&h, body, n, out, cap) : 0;
}

static lr_refusal_t refuse(uint8_t reason, uint32_t echo, uint8_t *reply, size_t cap, lr_rx_t *rx)
{
	lr_control_t c = { .type = LR_T_REFUSE, .reason = reason, .major = LR_MAJOR, .minor = LR_MINOR, .echo = echo };
	size_t const n = handshake_frame(&c, LR_MAJOR, reply, cap);
	if (!n) {
		return LR_REPLY_BUFFER;
	}
	*rx = (lr_rx_t){ .event = LR_EV_REFUSED, .reason = reason, .reply = n };
	return LR_OK;
}

static lr_refusal_t foreign_major(uint8_t const *b, size_t len, uint8_t *reply, size_t cap, lr_rx_t *rx)
{
	// the CRC and length held: the header and the first payload byte are readable
	if (b[2] != LR_CH_CONTROL || get16(b + 6) != 0 || len <= LR_HEADER_LEN || b[LR_HEADER_LEN] != LR_T_HELLO) {
		return LR_VERSION;
	}
	// no echo: the nonce's place is unknown across majors
	return refuse(LR_R_MAJOR, 0, reply, cap, rx);
}

// Device: judges a HELLO; 0 = accept
static uint8_t judge_hello(lr_link_t const *l, lr_hello_t const *h)
{
	if (h->major != LR_MAJOR) {
		return LR_R_MAJOR;
	}
	if (seen_nonce(l, h->nonce)) {
		return LR_R_NONCE;
	}
	uint32_t const caps = h->caps & l->cfg.caps & LR_KNOWN_CAPS;
	if (!(caps & 1u) || (caps & l->cfg.required) != l->cfg.required) {
		return LR_R_CAPS;
	}
	uint16_t const frame = h->max_frame < l->cfg.max_frame ? h->max_frame : l->cfg.max_frame;
	if (!lr_config_usable(&l->cfg) || frame < LR_MIN_FRAME || h->window == 0 || !credits_ok(h->credits) ||
	    h->credits[0] == 0) {
		return LR_R_FRAME;
	}
	return 0;
}

static void establish(lr_link_t *l, uint16_t session, uint32_t caps, uint16_t max_frame, lr_hello_t const *h)
{
	l->state = LR_UP;
	l->session = session;
	l->last_session = session;
	l->caps = caps;
	l->max_frame = max_frame;
	l->tx_window = h->window;
	l->tx_next = l->tx_acked = l->rx_next = l->ack_out = 0;
	uint16_t tx[LR_CHANNELS], rx[LR_CHANNELS];
	masked(tx, h->credits, caps);
	masked(rx, l->cfg.credits, caps);
	for (int i = 0; i < LR_CHANNELS; i++) {
		l->chans[i] = (lr_chan_t){ .tx_credit = tx[i], .tx_max = tx[i], .rx_sent = rx[i], .rx_max = rx[i] };
	}
	l->up++;
}

static lr_refusal_t on_hello(lr_link_t *l, lr_hello_t const *h, uint8_t *reply, size_t cap, lr_rx_t *rx)
{
	uint8_t const reason = judge_hello(l, h);
	if (reason) {
		return refuse(reason, h->nonce, reply, cap, rx);
	}
	uint32_t const caps = h->caps & l->cfg.caps & LR_KNOWN_CAPS;
	uint16_t const max_frame = h->max_frame < l->cfg.max_frame ? h->max_frame : l->cfg.max_frame;
	uint16_t const session = session_tag(h->nonce, l->nonce, l->last_session);
	lr_control_t ack = { .type = LR_T_HELLO_ACK, .echo = h->nonce, .session = session };
	ack.hello = (lr_hello_t){ .major = (uint8_t)(LR_MAJOR + l->hook_major_bump), .minor = LR_MINOR, .caps = caps,
				  .max_frame = max_frame, .window = l->cfg.window, .nonce = l->nonce,
				  .build_id = l->cfg.build_id };
	masked(ack.hello.credits, l->cfg.credits, caps);
	size_t const n = handshake_frame(&ack, (uint8_t)(LR_MAJOR + (l->hook_hdr_major ? l->hook_major_bump : 0)), reply, cap);
	if (!n) {
		return LR_REPLY_BUFFER;
	}
	l->hook_major_bump = 0;
	l->hook_hdr_major = 0;
	bool const restarted = l->state == LR_UP;
	establish(l, session, caps, max_frame, h);
	remember_nonce(l, h->nonce);
	*rx = (lr_rx_t){ .event = LR_EV_UP, .reply = n, .caps = caps, .max_frame = max_frame, .peer_minor = h->minor,
			 .restarted = restarted };
	return LR_OK;
}

static lr_refusal_t on_handshake(lr_link_t *l, lr_frame_t const *f, uint8_t *reply, size_t cap, lr_rx_t *rx)
{
	lr_header_t const *h = &f->h;
	if (h->channel != LR_CH_CONTROL || h->seq || h->ack || h->credit) {
		return LR_NOT_ALLOWED;
	}
	lr_control_t c;
	if (!lr_control_decode(f->payload, f->len, &c)) {
		return LR_BAD_CONTROL;
	}
	// a device only answers HELLO; HELLO_ACK, REFUSE and the session messages do not belong in session 0
	return c.type == LR_T_HELLO ? on_hello(l, &c.hello, reply, cap, rx) : LR_NOT_ALLOWED;
}

// Every check of a session frame, without touching state: a refused frame leaves the link as it was.
// On success *credit and *control hold what on_session applies.
static lr_refusal_t check(lr_link_t const *l, lr_frame_t const *f, uint16_t *credit, lr_control_t *control, bool *is_ctl)
{
	lr_header_t const *h = &f->h;
	if (l->state != LR_UP) {
		return LR_NOT_UP;
	}
	if (h->session != l->session) {
		return LR_STALE_SESSION;
	}
	if (!((l->caps >> h->channel) & 1u)) {
		return LR_CHANNEL_OFF;
	}
	if (f->len > (size_t)(l->max_frame - LR_HEADER_LEN)) {
		return LR_OVERSIZE;
	}
	uint32_t const behind = h->seq - l->rx_next;
	if (behind) {
		return behind >= 0x80000000u ? LR_DUPLICATE : LR_GAP;
	}
	if (h->ack - l->tx_acked > l->tx_next - l->tx_acked) {
		return LR_BAD_ACK;
	}
	lr_chan_t const *c = &l->chans[h->channel];
	bool const data = f->len != 0;
	if (data && c->rx_sent == 0) {
		return LR_CREDIT_OVERFLOW;
	}
	if (data && h->seq - l->ack_out >= l->cfg.window) {
		return LR_WINDOW_OVERFLOW;
	}
	// the field is the peer's cumulative total: only the part not seen yet is new
	uint32_t const grant = (uint16_t)(h->credit - c->tx_seen);
	if ((uint32_t)c->tx_credit + grant > c->tx_max) {
		return LR_CREDIT_OVERFLOW;
	}
	*credit = (uint16_t)(c->tx_credit + grant);
	*is_ctl = false;
	if (data && h->channel == LR_CH_CONTROL) {
		if (!lr_control_decode(f->payload, f->len, control)) {
			return LR_BAD_CONTROL;
		}
		if (control->type != LR_T_IDENT_REQ && control->type != LR_T_IDENT) {
			return LR_NOT_ALLOWED;
		}
		*is_ctl = true;
	}
	return LR_OK;
}

static lr_refusal_t on_session(lr_link_t *l, lr_frame_t const *f, lr_rx_t *rx)
{
	uint16_t credit = 0;
	lr_control_t ctl;
	bool is_ctl;
	lr_refusal_t const r = check(l, f, &credit, &ctl, &is_ctl);
	if (r != LR_OK) {
		return r;
	}
	lr_chan_t *c = &l->chans[f->h.channel];
	l->tx_acked = f->h.ack;
	c->tx_credit = credit;
	c->tx_seen = f->h.credit;
	if (!f->len) {
		*rx = (lr_rx_t){ .event = LR_EV_ACK };
		return LR_OK;
	}
	c->rx_sent--;
	l->rx_next++;
	*rx = (lr_rx_t){ .event = is_ctl ? LR_EV_CONTROL : LR_EV_DATA, .channel = f->h.channel, .payload = f->payload,
			 .payload_len = f->len };
	if (is_ctl) {
		rx->control = ctl;
	}
	return LR_OK;
}

lr_refusal_t lr_on_frame(lr_link_t *l, uint8_t const *bytes, size_t len, uint8_t *reply, size_t reply_cap, lr_rx_t *rx)
{
	lr_frame_t f;
	lr_refusal_t r = lr_decode(bytes, len, &f);
	if (r == LR_OK) {
		r = f.h.session == 0 ? on_handshake(l, &f, reply, reply_cap, rx) : on_session(l, &f, rx);
	} else if (r == LR_VERSION) {
		r = foreign_major(bytes, len, reply, reply_cap, rx);
	}
	if (r == LR_OK) {
		l->rx_ok++;
	} else {
		l->refused[r]++;
	}
	return r;
}

// ---- sending ----

static lr_send_t can_send(lr_link_t *l, uint8_t ch, size_t len)
{
	if (l->state != LR_UP) {
		return LR_SEND_NOT_UP;
	}
	if (!((l->caps >> ch) & 1u)) {
		return LR_SEND_CHANNEL_OFF;
	}
	if (len == 0) {
		return LR_SEND_EMPTY;
	}
	if (len > (size_t)(l->max_frame - LR_HEADER_LEN)) {
		return LR_SEND_TOO_LARGE;
	}
	if (l->chans[ch].tx_credit == 0) {
		l->blocked_credit++;
		return LR_SEND_BLOCK_CREDIT;
	}
	if (l->tx_next - l->tx_acked >= l->tx_window) {
		l->blocked_window++;
		return LR_SEND_BLOCK_WINDOW;
	}
	return LR_SEND_OK;
}

// Bookkeeping after a frame left: the ack is out and the channel's grants are announced
static void announced(lr_link_t *l, uint8_t ch)
{
	lr_chan_t *c = &l->chans[ch];
	l->ack_out = l->rx_next;
	c->rx_sent = (uint16_t)(c->rx_sent + c->rx_pending);
	c->rx_total = (uint16_t)(c->rx_total + c->rx_pending);
	c->rx_pending = 0;
}

lr_send_t lr_send(lr_link_t *l, uint8_t ch, uint8_t const *payload, size_t len, uint8_t *out, size_t cap, size_t *n)
{
	lr_send_t const s = can_send(l, ch, len);
	if (s != LR_SEND_OK) {
		return s;
	}
	lr_chan_t *c = &l->chans[ch];
	lr_header_t const h = header(l, ch, l->tx_next, l->rx_next, (uint16_t)(c->rx_total + c->rx_pending));
	*n = lr_encode(&h, payload, len, out, cap);
	if (!*n) {
		return LR_SEND_SMALL_BUFFER;
	}
	l->tx_next++;
	c->tx_credit--;
	announced(l, ch);
	l->tx_ok++;
	return LR_SEND_OK;
}

lr_send_t lr_send_ident(lr_link_t *l, lr_ident_t const *id, uint8_t *out, size_t cap, size_t *n)
{
	lr_control_t c = { .type = LR_T_IDENT, .ident = *id };
	uint8_t body[LR_MAX_CONTROL];
	size_t const len = lr_control_encode(&c, body, sizeof body);
	return lr_send(l, LR_CH_CONTROL, body, len, out, cap, n);
}

lr_send_t lr_carrier(lr_link_t *l, uint8_t ch, uint8_t *out, size_t cap, size_t *n)
{
	if (l->state != LR_UP) {
		return LR_SEND_NOT_UP;
	}
	if (!((l->caps >> ch) & 1u)) {
		return LR_SEND_CHANNEL_OFF;
	}
	lr_chan_t *c = &l->chans[ch];
	if (c->rx_pending == 0 && l->rx_next == l->ack_out) {
		return LR_SEND_NOTHING;
	}
	lr_header_t const h = header(l, ch, l->tx_next, l->rx_next, (uint16_t)(c->rx_total + c->rx_pending));
	*n = lr_encode(&h, NULL, 0, out, cap);
	if (!*n) {
		return LR_SEND_SMALL_BUFFER;
	}
	announced(l, ch);
	return LR_SEND_OK;
}

bool lr_grant(lr_link_t *l, uint8_t ch, uint16_t n)
{
	if (l->state != LR_UP || !((l->caps >> ch) & 1u)) {
		return false;
	}
	lr_chan_t *c = &l->chans[ch];
	uint32_t const total = (uint32_t)c->rx_sent + c->rx_pending + n;
	if (total > c->rx_max) {
		return false;
	}
	c->rx_pending = (uint16_t)(total - c->rx_sent);
	return true;
}

bool lr_needs_carrier(lr_link_t const *l)
{
	if (l->state != LR_UP) {
		return false;
	}
	if (l->rx_next != l->ack_out) {
		return true;
	}
	for (int i = 0; i < LR_CHANNELS; i++) {
		if (l->chans[i].rx_pending) {
			return true;
		}
	}
	return false;
}

void lr_hook_skip_seq(lr_link_t *l)
{
	l->tx_next++;
}
