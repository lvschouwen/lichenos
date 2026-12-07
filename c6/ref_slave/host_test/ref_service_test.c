// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
// The reference slave's service layer against a simulated host, with fake hardware (clamp included).
#include "ref_service.h"
#include "test_util.h"

#define MAX_TX 32

typedef struct {
	uint8_t  bytes[LR_MAX_FRAME];
	size_t   len;
} tx_frame_t;

typedef struct {
	tx_frame_t tx[MAX_TX];
	int        tx_n;
	bool       tx_ok;
	uint8_t    bl_d, bl_k;
	uint32_t   next_random;
	int        logs;
	int        md5_calls;
	bool       md5_ok;
	char       last_log[96];
} fake_t;

static uint32_t f_heap_free(void *c) { (void)c; return 123456; }
static uint32_t f_heap_min(void *c) { (void)c; return 100000; }
static uint32_t f_random(void *c) { return ((fake_t *)c)->next_random++; }

static bool f_md5(void *c, uint8_t md5[16])
{
	fake_t *f = c;
	f->md5_calls++;
	if (!f->md5_ok) {
		return false;
	}
	for (int i = 0; i < 16; i++) {
		md5[i] = (uint8_t)(i + 1);
	}
	return true;
}

// The real driver clamps 1..9 % up to 10 and 81..100 % down to 80 (backlight_duty); the fake mirrors it
static uint8_t clamp(int p) { return p == 0 ? 0 : p < 10 ? 10 : p > 80 ? 80 : (uint8_t)p; }

static bool f_bl_set(void *c, int d, int k)
{
	fake_t *f = c;
	f->bl_d = clamp(d);
	f->bl_k = clamp(k);
	return true;
}

static bool f_bl_get(void *c, uint8_t *d, uint8_t *k)
{
	fake_t *f = c;
	*d = f->bl_d;
	*k = f->bl_k;
	return true;
}

static bool f_tx(void *c, uint8_t const *b, size_t n)
{
	fake_t *f = c;
	if (!f->tx_ok || f->tx_n >= MAX_TX) {
		return false;
	}
	memcpy(f->tx[f->tx_n].bytes, b, n);
	f->tx[f->tx_n++].len = n;
	return true;
}

static void f_log(void *c, char const *m)
{
	fake_t *f = c;
	f->logs++;
	snprintf(f->last_log, sizeof f->last_log, "%s", m);
}

#define NOW 1000u

typedef struct {
	fake_t        fake;
	ref_service_t svc;
	// the simulated host
	uint16_t session;
	uint32_t seq;       // next host seq
	uint32_t dev_next;  // next device seq the host expects (its ack)
	uint16_t grant[LR_CHANNELS]; // cumulative credits the host has granted the device
	uint32_t nonce;
} sim_t;

static ref_config_t config(void)
{
	return (ref_config_t){ .cfg = { .caps = 0x07, .max_frame = 1536, .window = 4, .credits = { 2, 2, 2, 0, 0, 0, 0 },
					.build_id = 0xC6C6C6C6 },
			       .chip = REF_CHIP_ESP32C6, .host_loss_ms = 5000 };
}

static void sim_init(sim_t *h)
{
	memset(h, 0, sizeof *h);
	h->fake.tx_ok = true;
	h->fake.md5_ok = true;
	h->fake.next_random = 0x1000;
	h->nonce = 0x11110000;
	ref_ops_t const ops = { f_heap_free, f_heap_min, f_bl_set, f_bl_get, f_random, f_md5, f_tx, f_log };
	ref_config_t const cfg = config();
	ref_service_init(&h->svc, &cfg, &ops, &h->fake);
}

static size_t hello_frame(sim_t *h, uint8_t *out, uint8_t major)
{
	lr_control_t c = { .type = LR_T_HELLO };
	c.hello = (lr_hello_t){ .major = major, .minor = 0, .caps = 0x7f, .max_frame = 1536, .window = 8,
				.credits = { 8, 8, 8, 8, 8, 8, 8 }, .nonce = h->nonce, .build_id = 0xAABBCCDD };
	uint8_t body[LR_MAX_CONTROL];
	size_t const n = lr_control_encode(&c, body, sizeof body);
	lr_header_t const hd = { .major = LR_MAJOR, .channel = LR_CH_CONTROL };
	return lr_encode(&hd, body, n, out, LR_MAX_FRAME);
}

// Handshake; leaves the simulated host in the new session. Returns the HELLO_ACK's advertised major.
static int connect(sim_t *h, uint32_t now)
{
	uint8_t f[LR_MAX_FRAME];
	h->nonce += 0x101; // fresh nonce for every attempt
	int const before = h->fake.tx_n;
	CHECK(ref_service_rx(&h->svc, f, hello_frame(h, f, LR_MAJOR), now));
	CHECK_INT(h->fake.tx_n, before + 1);
	lr_frame_t fr;
	CHECK_INT(lr_decode(h->fake.tx[before].bytes, h->fake.tx[before].len, &fr), LR_OK);
	lr_control_t ack;
	CHECK(lr_control_decode(fr.payload, fr.len, &ack) && ack.type == LR_T_HELLO_ACK);
	h->session = ack.session;
	h->seq = h->dev_next = 0;
	memset(h->grant, 0, sizeof h->grant);
	return ack.hello.major;
}

// A host payload frame; returns what ref_service_rx said
static bool host_send(sim_t *h, uint8_t ch, uint8_t const *p, size_t n, uint32_t now)
{
	uint8_t f[LR_MAX_FRAME];
	lr_header_t const hd = { .major = LR_MAJOR, .channel = ch, .session = h->session, .seq = h->seq,
				 .ack = h->dev_next, .credit = h->grant[ch] };
	size_t const len = lr_encode(&hd, p, n, f, sizeof f);
	bool const ok = ref_service_rx(&h->svc, f, len, now);
	if (ok && n) {
		h->seq++;
	}
	return ok;
}

// Takes the frames the device sent since index `from`; tracks the host's ack. Returns the last decoded frame.
static lr_frame_t last_tx(sim_t *h)
{
	lr_frame_t fr = { 0 };
	if (h->fake.tx_n <= 0) {
		CHECK_INT(h->fake.tx_n, 1); // at least one frame expected
		return fr;
	}
	tx_frame_t const *t = &h->fake.tx[h->fake.tx_n - 1];
	CHECK_INT(lr_decode(t->bytes, t->len, &fr), LR_OK);
	return fr;
}

static void sync_ack(sim_t *h)
{
	for (int i = 0; i < h->fake.tx_n; i++) {
		lr_frame_t fr;
		if (lr_decode(h->fake.tx[i].bytes, h->fake.tx[i].len, &fr) == LR_OK && fr.len && fr.h.session == h->session &&
		    fr.h.seq + 1 > h->dev_next) {
			h->dev_next = fr.h.seq + 1;
		}
	}
}

static void test_ident(void)
{
	sim_t h;
	sim_init(&h);
	CHECK_INT(connect(&h, NOW), 1);
	uint8_t const req[1] = { LR_T_IDENT_REQ };
	CHECK(host_send(&h, LR_CH_CONTROL, req, 1, NOW));
	lr_frame_t const f = last_tx(&h);
	lr_control_t c;
	CHECK(lr_control_decode(f.payload, f.len, &c) && c.type == LR_T_IDENT);
	CHECK_INT(c.ident.chip, REF_CHIP_ESP32C6);
	CHECK_INT(c.ident.free_heap, 123456);
	CHECK_INT(c.ident.min_heap, 100000);
	CHECK_INT(c.ident.build_id, 0xC6C6C6C6);
	CHECK_INT(c.ident.md5[15], 16);
	// the image is hashed once, on the first request
	h.grant[LR_CH_CONTROL]++;
	sync_ack(&h);
	CHECK(host_send(&h, LR_CH_CONTROL, req, 1, NOW));
	CHECK_INT(h.fake.md5_calls, 1);
	CHECK_INT(h.svc.link.refused[LR_CREDIT_OVERFLOW], 0);
	CHECK_INT(f.h.ack, 1);   // the reply acks the request
	CHECK_INT(f.h.credit, 1); // and grants the control buffer back
}

static void test_ident_without_image_md5(void)
{
	sim_t h;
	sim_init(&h);
	h.fake.md5_ok = false;
	connect(&h, NOW);
	uint8_t const req[1] = { LR_T_IDENT_REQ };
	CHECK(host_send(&h, LR_CH_CONTROL, req, 1, NOW));
	lr_frame_t const f = last_tx(&h);
	lr_control_t c;
	CHECK(lr_control_decode(f.payload, f.len, &c) && c.type == LR_T_IDENT);
	for (int i = 0; i < 16; i++) {
		CHECK_INT(c.ident.md5[i], 0);
	}
	CHECK_INT(c.ident.free_heap, 123456); // the rest of the IDENT still arrives
}

static void test_echo_and_credit_cycle(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	// 7 echoes through a diag credit of 2: only works if every frame's credit is granted back
	for (int i = 0; i < 7; i++) {
		uint8_t const p[4] = { REF_DIAG_ECHO, (uint8_t)i, 0xAA, 0x55 };
		CHECK(host_send(&h, LR_CH_DIAG, p, sizeof p, NOW));
		lr_frame_t const f = last_tx(&h);
		CHECK_INT(f.h.channel, LR_CH_DIAG);
		CHECK_INT(f.len, 4);
		CHECK_INT(f.payload[0], 0x81);
		CHECK(memcmp(f.payload + 1, p + 1, 3) == 0);
		CHECK_INT(f.h.seq, i);
		CHECK_INT(f.h.ack, i + 1);
		CHECK_INT(f.h.credit, i + 1); // cumulative grants
		h.grant[LR_CH_DIAG]++;        // the host returns the credit the reply used
		sync_ack(&h);
	}
	CHECK_INT(h.svc.link.refused[LR_CREDIT_OVERFLOW], 0);
	CHECK_INT(h.svc.tx_dropped, 0);
}

static void test_unknown_ops_and_bad_args(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t p[2] = { 0x77, 0 };
	CHECK(host_send(&h, LR_CH_DIAG, p, 2, NOW));
	lr_frame_t f = last_tx(&h);
	CHECK(f.len == 2 && f.payload[0] == REF_UNKNOWN_OP && f.payload[1] == 0x77);
	h.grant[LR_CH_DIAG]++;
	sync_ack(&h);
	uint8_t const bad[2] = { REF_DIAG_HOOK_WITHHOLD, 7 };
	CHECK(host_send(&h, LR_CH_DIAG, bad, 2, NOW));
	f = last_tx(&h);
	CHECK(f.len == 2 && f.payload[0] == (REF_DIAG_HOOK_WITHHOLD | 0x80) && f.payload[1] == 1);
	uint8_t const blbad[3] = { REF_BL_SET, 101, 5 };
	CHECK(host_send(&h, LR_CH_BACKLIGHT, blbad, 3, NOW));
	f = last_tx(&h);
	CHECK(f.len == 2 && f.payload[0] == REF_UNKNOWN_OP);
}

static void test_hook_ops_need_exactly_the_op_byte(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	static uint8_t const ops[] = { REF_DIAG_HOOK_MAJOR, REF_DIAG_HOOK_DUP_SEQ, REF_DIAG_HOOK_SKIP_SEQ,
				       REF_DIAG_HOOK_CLEAR, REF_DIAG_HOOK_MAJOR_HDR };
	for (unsigned i = 0; i < sizeof ops; i++) {
		uint8_t const p[2] = { ops[i], 0x55 };
		CHECK(host_send(&h, LR_CH_DIAG, p, 2, NOW));
		lr_frame_t const f = last_tx(&h);
		CHECK(f.len == 2 && f.payload[0] == (ops[i] | 0x80) && f.payload[1] == 1);
		h.grant[LR_CH_DIAG]++;
		sync_ack(&h);
	}
	// none of them armed anything: the next echo is a single frame with seq continuing, the HELLO_ACK is plain
	int const before = h.fake.tx_n;
	uint8_t const e[1] = { REF_DIAG_ECHO };
	CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW));
	CHECK_INT(h.fake.tx_n, before + 1);
	CHECK_INT(last_tx(&h).h.seq, 5);
	CHECK_INT(connect(&h, NOW), 1);
	CHECK_INT(h.fake.tx[h.fake.tx_n - 1].bytes[0], 1);
}

static void test_backlight_clamp_and_readback(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	static struct { int d, k, ad, ak; } const cases[] = { { 50, 20, 50, 20 }, { 5, 95, 10, 80 }, { 0, 100, 0, 80 }, { 10, 80, 10, 80 } };
	for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; i++) {
		uint8_t const p[3] = { REF_BL_SET, (uint8_t)cases[i].d, (uint8_t)cases[i].k };
		CHECK(host_send(&h, LR_CH_BACKLIGHT, p, 3, NOW));
		lr_frame_t const f = last_tx(&h);
		CHECK(f.len == 4 && f.payload[0] == 0x81 && f.payload[1] == 0);
		CHECK_INT(f.payload[2], cases[i].ad);
		CHECK_INT(f.payload[3], cases[i].ak);
		h.grant[LR_CH_BACKLIGHT]++;
		sync_ack(&h);
	}
	uint8_t const get[1] = { REF_BL_GET };
	CHECK(host_send(&h, LR_CH_BACKLIGHT, get, 1, NOW));
	lr_frame_t const f = last_tx(&h);
	CHECK(f.len == 4 && f.payload[0] == 0x82 && f.payload[1] == 0 && f.payload[2] == 10 && f.payload[3] == 80);
}

static void test_withhold_hook(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t const on[2] = { REF_DIAG_HOOK_WITHHOLD, 1 };
	CHECK(host_send(&h, LR_CH_DIAG, on, 2, NOW));
	h.grant[LR_CH_DIAG]++;
	sync_ack(&h);
	uint8_t const get[1] = { REF_BL_GET };
	CHECK(host_send(&h, LR_CH_BACKLIGHT, get, 1, NOW));
	h.grant[LR_CH_BACKLIGHT]++;
	sync_ack(&h);
	CHECK(host_send(&h, LR_CH_BACKLIGHT, get, 1, NOW));
	h.grant[LR_CH_BACKLIGHT]++;
	sync_ack(&h);
	// the backlight credit of 2 is spent and none came back: the third frame is refused
	CHECK(!host_send(&h, LR_CH_BACKLIGHT, get, 1, NOW));
	CHECK_INT(h.svc.link.refused[LR_CREDIT_OVERFLOW], 1);
	CHECK_INT(last_tx(&h).h.channel == LR_CH_BACKLIGHT ? last_tx(&h).h.credit : 0, 0); // no grant announced meanwhile
	uint8_t const off[2] = { REF_DIAG_HOOK_WITHHOLD, 0 };
	CHECK(host_send(&h, LR_CH_DIAG, off, 2, NOW));
	h.grant[LR_CH_DIAG]++;
	sync_ack(&h);
	// the two held credits are announced on a carrier of the backlight channel
	bool announced = false;
	for (int i = 0; i < h.fake.tx_n; i++) {
		lr_frame_t f;
		if (lr_decode(h.fake.tx[i].bytes, h.fake.tx[i].len, &f) == LR_OK && f.h.channel == LR_CH_BACKLIGHT && f.len == 0 &&
		    f.h.credit == 2) {
			announced = true;
		}
	}
	CHECK(announced);
	CHECK(host_send(&h, LR_CH_BACKLIGHT, get, 1, NOW));
}

static void test_dup_and_skip_hooks(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t const dup[1] = { REF_DIAG_HOOK_DUP_SEQ };
	CHECK(host_send(&h, LR_CH_DIAG, dup, 1, NOW)); // its own reply is the frame that gets duplicated
	CHECK_INT(h.fake.tx_n, 3);                      // HELLO_ACK + reply + the duplicate
	CHECK(h.fake.tx[1].len == h.fake.tx[2].len && memcmp(h.fake.tx[1].bytes, h.fake.tx[2].bytes, h.fake.tx[1].len) == 0);
	h.grant[LR_CH_DIAG]++;
	sync_ack(&h);
	uint8_t const skip[1] = { REF_DIAG_HOOK_SKIP_SEQ };
	CHECK(host_send(&h, LR_CH_DIAG, skip, 1, NOW));
	lr_frame_t const f = last_tx(&h);
	CHECK_INT(f.h.seq, 2); // seq 0 and its duplicate, then the skipped 1
	// the hook is one-shot
	h.grant[LR_CH_DIAG]++;
	h.dev_next = 3;
	uint8_t const e[1] = { REF_DIAG_ECHO };
	CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW));
	CHECK_INT(last_tx(&h).h.seq, 3);
}

static void test_major_hook_and_hooks_clear_on_new_session(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t const maj[1] = { REF_DIAG_HOOK_MAJOR };
	uint8_t const dup[1] = { REF_DIAG_HOOK_DUP_SEQ };
	CHECK(host_send(&h, LR_CH_DIAG, maj, 1, NOW));
	h.grant[LR_CH_DIAG]++;
	sync_ack(&h);
	CHECK(host_send(&h, LR_CH_DIAG, dup, 1, NOW));
	CHECK_INT(connect(&h, NOW), 2); // advertises major + 1 once
	CHECK_INT(connect(&h, NOW), 1);
	// the dup armed in the old session is gone
	int const before = h.fake.tx_n;
	uint8_t const e[1] = { REF_DIAG_ECHO };
	CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW));
	CHECK_INT(h.fake.tx_n, before + 1);
}

// What the HELLO_ACK of the next handshake looks like; the header major is byte 0 of the frame
static void test_major_hdr_hook(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t const maj[1] = { REF_DIAG_HOOK_MAJOR_HDR };
	CHECK(host_send(&h, LR_CH_DIAG, maj, 1, NOW));
	int const before = h.fake.tx_n;
	uint8_t f[LR_MAX_FRAME];
	h.nonce += 0x101;
	CHECK(ref_service_rx(&h.svc, f, hello_frame(&h, f, LR_MAJOR), NOW));
	CHECK_INT(h.fake.tx[before].bytes[0], 2); // header major
	CHECK_INT(lr_decode(h.fake.tx[before].bytes, h.fake.tx[before].len, &(lr_frame_t){ 0 }), LR_VERSION);
	// the next handshake is ordinary again
	CHECK_INT(connect(&h, NOW), 1);
	CHECK_INT(h.fake.tx[h.fake.tx_n - 1].bytes[0], 1);
}

static void test_sequence_checks(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t const e[1] = { REF_DIAG_ECHO };
	CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW));
	h.grant[LR_CH_DIAG]++;
	sync_ack(&h);
	int const n = h.fake.tx_n;
	h.seq = 0; // replay seq 0
	CHECK(!host_send(&h, LR_CH_DIAG, e, 1, NOW));
	CHECK_INT(h.svc.link.refused[LR_DUPLICATE], 1);
	h.seq = 9; // skip ahead
	CHECK(!host_send(&h, LR_CH_DIAG, e, 1, NOW));
	CHECK_INT(h.svc.link.refused[LR_GAP], 1);
	CHECK_INT(h.fake.tx_n, n); // refusals answer nothing
}

static void test_host_loss(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	CHECK(!ref_service_tick(&h.svc, NOW + 4999));
	CHECK_INT(h.svc.link.state, LR_UP);
	CHECK(ref_service_tick(&h.svc, NOW + 5000));
	CHECK_INT(h.svc.link.state, LR_DOWN);
	CHECK_INT(h.svc.host_losses, 1);
	CHECK(h.fake.logs >= 2);
	CHECK(!ref_service_tick(&h.svc, NOW + 9000)); // declared once
	uint8_t const e[1] = { REF_DIAG_ECHO };
	CHECK(!host_send(&h, LR_CH_DIAG, e, 1, NOW + 6000)); // a session frame needs a fresh HELLO
	CHECK_INT(h.svc.link.refused[LR_NOT_UP], 1);
	// the old HELLO is refused as a replay; a fresh one brings the link up again
	uint8_t f[LR_MAX_FRAME];
	size_t const n = hello_frame(&h, f, LR_MAJOR);
	int const before = h.fake.tx_n;
	CHECK(ref_service_rx(&h.svc, f, n, NOW + 6000));
	lr_frame_t fr;
	CHECK_INT(lr_decode(h.fake.tx[before].bytes, h.fake.tx[before].len, &fr), LR_OK);
	lr_control_t c;
	CHECK(lr_control_decode(fr.payload, fr.len, &c) && c.type == LR_T_REFUSE && c.reason == LR_R_NONCE);
	CHECK_INT(h.svc.link.state, LR_DOWN);
	CHECK_INT(connect(&h, NOW + 6000), 1);
	CHECK_INT(h.svc.link.state, LR_UP);
}

static void test_traffic_keeps_the_link_alive(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t const e[1] = { REF_DIAG_ECHO };
	for (uint32_t t = 0; t < 4; t++) {
		CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW + 4000 * (t + 1)));
		h.grant[LR_CH_DIAG]++;
		sync_ack(&h);
		CHECK(!ref_service_tick(&h.svc, NOW + 4000 * (t + 1) + 100));
	}
	// a refused frame is no sign of life
	h.seq = 99;
	CHECK(!host_send(&h, LR_CH_DIAG, e, 1, NOW + 17000));
	CHECK(ref_service_tick(&h.svc, NOW + 21000));
}

static void test_tx_failure_downs_the_link(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	h.fake.tx_ok = false;
	uint8_t const e[1] = { REF_DIAG_ECHO };
	CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW));
	CHECK_INT(h.svc.link.state, LR_DOWN);
	CHECK_INT(h.svc.tx_failures, 1);
}

static void test_new_hello_while_up_restarts(void)
{
	sim_t h;
	sim_init(&h);
	connect(&h, NOW);
	uint8_t const e[1] = { REF_DIAG_ECHO };
	CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW));
	uint16_t const old = h.session;
	connect(&h, NOW);
	CHECK(h.session != old && h.session != 0); // never the previous tag
	CHECK(host_send(&h, LR_CH_DIAG, e, 1, NOW));
	CHECK_INT(last_tx(&h).h.seq, 0); // the sequences restarted
}

int main(void)
{
	test_ident();
	test_ident_without_image_md5();
	test_major_hdr_hook();
	test_echo_and_credit_cycle();
	test_unknown_ops_and_bad_args();
	test_hook_ops_need_exactly_the_op_byte();
	test_backlight_clamp_and_readback();
	test_withhold_hook();
	test_dup_and_skip_hooks();
	test_major_hook_and_hooks_clear_on_new_session();
	test_sequence_checks();
	test_host_loss();
	test_traffic_keeps_the_link_alive();
	test_tx_failure_downs_the_link();
	test_new_hello_while_up_restarts();
	printf("ref_service tests: %d checks, %d failed\n", g_checks, g_fail);
	return g_fail ? 1 : 0;
}
