// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
// Runs the C codec and the device link against the golden vectors in shared/link/vectors (#721), byte for byte.
// The Rust crate generated them; this is the cross-check that two independent implementations agree.
#include "link_ref.h"
#include "test_util.h"

#ifndef VECTORS_DIR
#error "VECTORS_DIR must point at shared/link/vectors"
#endif

#define LINE_MAX_LEN 8192

static char const *reason_name(uint8_t r)
{
	static char const *const names[] = { "?", "MajorMismatch", "Caps", "Frame", "Nonce" };
	return r < 5 ? names[r] : "?";
}

static void describe_frame(unsigned char const *b, size_t n, char *out, size_t cap)
{
	lr_frame_t f;
	lr_refusal_t const r = lr_decode(b, n, &f);
	if (r != LR_OK) {
		snprintf(out, cap, "refuse %s", lr_refusal_name(r));
		return;
	}
	char hex[LR_MAX_FRAME * 2 + 1];
	tohex(f.payload, f.len, hex);
	snprintf(out, cap, "ok major=%u minor=%u channel=%u session=%u seq=%u ack=%u credit=%u payload=%s", f.h.major,
		 f.h.minor, f.h.channel, f.h.session, f.h.seq, f.h.ack, f.h.credit, f.len ? hex : "-");
}

static int hello_fields(lr_hello_t const *h, char *out, size_t cap)
{
	return snprintf(out, cap,
			"major=%u minor=%u caps=0x%02x max_frame=%u window=%u credits=%u,%u,%u,%u,%u,%u,%u nonce=0x%08x "
			"build_id=0x%08x",
			h->major, h->minor, h->caps, h->max_frame, h->window, h->credits[0], h->credits[1], h->credits[2],
			h->credits[3], h->credits[4], h->credits[5], h->credits[6], h->nonce, h->build_id);
}

static void describe_control(unsigned char const *p, size_t n, char *out, size_t cap)
{
	lr_control_t c;
	if (!lr_control_decode(p, n, &c)) {
		snprintf(out, cap, "refuse BadControl");
		return;
	}
	char f[400];
	switch (c.type) {
	case LR_T_HELLO:
		hello_fields(&c.hello, f, sizeof f);
		snprintf(out, cap, "HELLO %s", f);
		break;
	case LR_T_HELLO_ACK:
		hello_fields(&c.hello, f, sizeof f);
		snprintf(out, cap, "HELLO_ACK %s echo=0x%08x session=0x%04x", f, c.echo, c.session);
		break;
	case LR_T_REFUSE:
		snprintf(out, cap, "REFUSE reason=%s major=%u minor=%u echo=0x%08x", reason_name(c.reason), c.major,
			 c.minor, c.echo);
		break;
	case LR_T_IDENT_REQ:
		snprintf(out, cap, "IDENT_REQ");
		break;
	default: {
		char md5[33];
		tohex(c.ident.md5, 16, md5);
		snprintf(out, cap, "IDENT chip=%u major=%u minor=%u build_id=0x%08x md5=%s free_heap=%u min_heap=%u",
			 c.ident.chip, c.ident.major, c.ident.minor, c.ident.build_id, md5, c.ident.free_heap,
			 c.ident.min_heap);
	}
	}
}

static void describe_rx(lr_refusal_t r, lr_rx_t const *rx, char *out, size_t cap)
{
	if (r != LR_OK) {
		snprintf(out, cap, "device refuse %s", lr_refusal_name(r));
		return;
	}
	char hex[LR_MAX_FRAME * 2 + 1];
	switch (rx->event) {
	case LR_EV_UP:
		snprintf(out, cap, "device Up caps=0x%02x max_frame=%u peer_minor=%u restarted=%s", rx->caps, rx->max_frame,
			 rx->peer_minor, rx->restarted ? "true" : "false");
		break;
	case LR_EV_REFUSED:
		snprintf(out, cap, "device Refused %s local=true", reason_name(rx->reason));
		break;
	case LR_EV_DATA:
		tohex(rx->payload, rx->payload_len, hex);
		snprintf(out, cap, "device Data channel=%u payload=%s", rx->channel, hex);
		break;
	case LR_EV_CONTROL: {
		unsigned char b[LR_MAX_CONTROL];
		size_t const n = lr_control_encode(&rx->control, b, sizeof b);
		char d[400];
		describe_control(b, n, d, sizeof d);
		snprintf(out, cap, "device Control %s", d);
		break;
	}
	default:
		snprintf(out, cap, "device Ack");
	}
}

static FILE *open_vectors(char const *file)
{
	char path[512];
	// cppcheck-suppress invalidPrintfArgType_s ; VECTORS_DIR is a string literal the build defines
	snprintf(path, sizeof path, "%s/%s", VECTORS_DIR, file);
	FILE *fp = fopen(path, "r");
	if (!fp) {
		fprintf(stderr, "cannot open %s\n", path);
		exit(2);
	}
	return fp;
}

// The next data line (not blank, not a comment), chomped; false at the end
static bool next_line(FILE *fp, char *line, size_t cap)
{
	while (fgets(line, (int)cap, fp)) {
		chomp(line);
		if (line[0] && line[0] != '#') {
			return true;
		}
	}
	return false;
}

static void test_frames(void)
{
	FILE *fp = open_vectors("frames.txt");
	static char line[LINE_MAX_LEN];
	int cases = 0;
	while (next_line(fp, line, sizeof line)) {
		char *f[4];
		CHECK_INT(split_fields(line, f, 3), 3);
		unsigned char b[LR_MAX_FRAME + 64];
		int const n = unhex(f[1], b, sizeof b);
		CHECK(n >= 0);
		char got[3300];
		describe_frame(b, (size_t)n, got, sizeof got);
		if (strcmp(got, f[2]) != 0) {
			fprintf(stderr, "frames.txt %s\n", f[0]);
		}
		CHECK_STR(got, f[2]);
		cases++;
	}
	CHECK(cases > 20);
	fclose(fp);
}

static void test_control(void)
{
	FILE *fp = open_vectors("control.txt");
	static char line[LINE_MAX_LEN];
	int cases = 0;
	while (next_line(fp, line, sizeof line)) {
		char *f[4];
		CHECK_INT(split_fields(line, f, 3), 3);
		unsigned char b[128], again[LR_MAX_CONTROL];
		int const n = unhex(f[1], b, sizeof b);
		CHECK(n >= 0);
		char got[3300];
		describe_control(b, (size_t)n, got, sizeof got);
		if (strcmp(got, f[2]) != 0) {
			fprintf(stderr, "control.txt %s\n", f[0]);
		}
		CHECK_STR(got, f[2]);
		// a decoded message must re-encode to the same bytes
		lr_control_t c;
		if (lr_control_decode(b, (size_t)n, &c)) {
			size_t const m = lr_control_encode(&c, again, sizeof again);
			CHECK(m == (size_t)n && memcmp(again, b, m) == 0);
		}
		cases++;
	}
	CHECK(cases > 10);
	fclose(fp);
}

// The device config of a scenario (README: "Vector files")
static lr_config_t scenario_config(char const *name)
{
	lr_config_t c = { .caps = 0x7f, .max_frame = 1536, .window = 4, .credits = { 2, 2, 2, 4, 4, 2, 2 },
			  .build_id = 0xaabbccdd };
	if (strcmp(name, "caps-intersection") == 0) {
		c.caps = 0x1f;
	} else if (strcmp(name, "stale-refuse") == 0) {
		c.required = 1u << 3;
	} else if (strcmp(name, "window-and-frame-size") == 0) {
		c.max_frame = 512;
		c.credits[3] = 8;
	}
	return c;
}

static void test_handshake(void)
{
	FILE *fp = open_vectors("handshake.txt");
	static char line[LINE_MAX_LEN];
	char scenario[64] = "";
	lr_link_t link;
	unsigned char reply[LR_MAX_FRAME];
	size_t pending = 0; // bytes of the device's last reply that a D->H line must show
	int cases = 0, scenarios = 0;
	while (next_line(fp, line, sizeof line)) {
		char *f[5];
		CHECK_INT(split_fields(line, f, 4), 4);
		if (strcmp(scenario, f[0]) != 0) {
			CHECK_INT(pending, 0);
			snprintf(scenario, sizeof scenario, "%s", f[0]);
			lr_config_t const cfg = scenario_config(scenario);
			lr_link_init(&link, &cfg);
			lr_set_nonce(&link, 0x55667788);
			pending = 0;
			scenarios++;
		}
		static unsigned char frame[LR_MAX_FRAME + 64];
		int const n = unhex(f[2], frame, sizeof frame);
		CHECK(n >= 0);
		if (strcmp(f[1], "H->D") == 0) {
			CHECK_INT(pending, 0); // a reply the vectors did not record
			lr_rx_t rx = { 0 };
			lr_refusal_t const r = lr_on_frame(&link, frame, (size_t)n, reply, sizeof reply, &rx);
			char got[3300];
			describe_rx(r, &rx, got, sizeof got);
			if (strcmp(got, f[3]) != 0) {
				fprintf(stderr, "handshake.txt %s\n", scenario);
			}
			CHECK_STR(got, f[3]);
			pending = r == LR_OK ? rx.reply : 0;
		} else {
			CHECK_STR(f[1], "D->H");
			CHECK(pending != 0); // a D->H line without a device reply
			CHECK(pending == (size_t)n && memcmp(reply, frame, pending) == 0);
			if (pending != (size_t)n) {
				fprintf(stderr, "handshake.txt %s: reply bytes differ\n", scenario);
			}
			pending = 0;
		}
		cases++;
	}
	CHECK_INT(pending, 0);
	CHECK(cases > 40 && scenarios >= 7);
	fclose(fp);
}

static void test_crc_check_value(void)
{
	CHECK(lr_crc32(0, (uint8_t const *)"123456789", 9) == 0xCBF43926u);
	CHECK(lr_crc32(lr_crc32(0, (uint8_t const *)"1234", 4), (uint8_t const *)"56789", 5) == 0xCBF43926u);
}

int main(void)
{
	test_crc_check_value();
	test_frames();
	test_control();
	test_handshake();
	printf("link_ref tests: %d checks, %d failed\n", g_checks, g_fail);
	return g_fail ? 1 : 0;
}
