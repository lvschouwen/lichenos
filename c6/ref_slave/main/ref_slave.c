// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
/*
 * Temporary C reference SDIO slave for the C6 (#723, deleted after C3). It speaks the Lichen link protocol (#721) so the
 * P4's link driver (#636) has a counterpart before the Rust C6 kernel exists.
 *
 * Radios off: no Wi-Fi, no Bluetooth, no esp_hosted, no 802.15.4, and the SX1262 held in reset (GPIO1 low) for the
 * image's whole life, so nothing can transmit. The backlight comes first, as in the production C6 image.
 *
 * One task owns the SDIO slave: it receives one frame at a time, hands it to the pure service layer (ref_service.c) and
 * transmits what that returns. Every wait is bounded; a host that stops reading ends the session instead of hanging.
 */
#include "backlight.h"
#include "driver/gpio.h"
#include "driver/sdio_slave.h"
#include "esp_app_desc.h"
#include "esp_image_format.h"
#include "esp_ota_ops.h"
#include "esp_partition.h"
#include "esp_rom_md5.h"
#include "esp_log.h"
#include "bootloader_random.h"
#include "esp_random.h"
#include "esp_system.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "ref_service.h"
#include "soc/soc.h"

#include <string.h>

#define TAG            "ref_slave"
#define SX1262_RESET   GPIO_NUM_1 // active low: held low, the LoRa radio can not transmit
#define RX_BUFFERS     8          // one frame per buffer, so a credit is a buffer
#define TX_QUEUE       2
#define RX_POLL_MS     250
#define TX_WAIT_MS     2000       // a host that does not read a frame for this long is gone
// No valid frame for this long: the session is void and a fresh HELLO is required. An idle host therefore needs a
// keepalive: a payload frame (IDENT_REQ or a diag echo; the host's carrier is empty when it has nothing to ack, so it
// cannot serve) at least every 15 s. #636 must send one, or the link drops by itself while idle.
#define HOST_LOSS_MS   15000
// Host interrupt bit raised after slave_recover: the device's PKT_LEN and TOKEN1 counters restarted at 0
#define HOSTINT_COUNTERS_RESET 7
#define TASK_STACK     6144
#define TASK_PRIORITY  5
#define LINK_CHIP_C6   REF_CHIP_ESP32C6

static DMA_ATTR uint8_t rx_buf[RX_BUFFERS][LR_MAX_FRAME];
static DMA_ATTR uint8_t tx_buf[LR_MAX_FRAME];
static sdio_slave_buf_handle_t rx_handle[RX_BUFFERS];
static ref_service_t service;

static uint32_t now_ms(void)
{
	return (uint32_t)(esp_timer_get_time() / 1000);
}

// ---- ref_ops_t over the real hardware ----

static uint32_t op_heap_free(void *ctx)
{
	(void)ctx;
	return esp_get_free_heap_size();
}

static uint32_t op_heap_min(void *ctx)
{
	(void)ctx;
	return esp_get_minimum_free_heap_size();
}

static bool op_bl_set(void *ctx, int display, int keyboard)
{
	(void)ctx;
	return backlight_apply_pair(display, keyboard);
}

static bool op_bl_get(void *ctx, uint8_t *display, uint8_t *keyboard)
{
	(void)ctx;
	return backlight_applied(BL_DISPLAY, display) && backlight_applied(BL_KEYBOARD, keyboard);
}

static uint32_t op_random(void *ctx)
{
	(void)ctx;
	// without the Wi-Fi/BT entropy source esp_random is only pseudo-random; the bootloader RNG feeds it while we draw
	bootloader_random_enable();
	uint32_t const r = esp_random();
	bootloader_random_disable();
	return r;
}

// MD5 over the running image as the C6 ROM would report it for the app part: image_len bytes from the partition start.
// Flash reads only (esp_partition_read), no mapping.
static bool op_image_md5(void *ctx, uint8_t md5[16])
{
	(void)ctx;
	esp_partition_t const *part = esp_ota_get_running_partition();
	if (!part) {
		return false;
	}
	esp_partition_pos_t const pos = { .offset = part->address, .size = part->size };
	esp_image_metadata_t meta;
	if (esp_image_get_metadata(&pos, &meta) != ESP_OK) {
		return false;
	}
	static uint8_t chunk[512];
	md5_context_t ctx5;
	esp_rom_md5_init(&ctx5);
	for (size_t off = 0; off < meta.image_len; off += sizeof chunk) {
		size_t const n = meta.image_len - off < sizeof chunk ? meta.image_len - off : sizeof chunk;
		if (esp_partition_read(part, off, chunk, n) != ESP_OK) {
			return false;
		}
		esp_rom_md5_update(&ctx5, chunk, (uint32_t)n);
	}
	esp_rom_md5_final(md5, &ctx5);
	return true;
}

static void op_log(void *ctx, char const *msg)
{
	(void)ctx;
	ESP_LOGI(TAG, "%s (stack high water %u B)", msg, (unsigned)uxTaskGetStackHighWaterMark(NULL));
}

// Puts the SDIO slave back at a clean state after the host stopped reading: queued frames and received data are
// flushed, every receive buffer is loaded again. sdio_slave_reset zeroes PKT_LEN and TOKEN1 on this side only, so the
// host's counters no longer match: it must reset its own (essl_reset_cnt on an ESP host) when it sees host interrupt
// HOSTINT_COUNTERS_RESET, which is raised once the slave is running again, and then send a fresh HELLO.
static void slave_recover(void)
{
	sdio_slave_stop();
	sdio_slave_reset();
	void *arg;
	while (sdio_slave_send_get_finished(&arg, 0) == ESP_OK) {
	}
	sdio_slave_buf_handle_t h;
	while (sdio_slave_recv(&h, NULL, NULL, 0) == ESP_OK) {
		sdio_slave_recv_load_buf(h);
	}
	sdio_slave_start();
	sdio_slave_send_host_int(HOSTINT_COUNTERS_RESET);
}

static bool op_tx(void *ctx, uint8_t const *frame, size_t len)
{
	(void)ctx;
	memcpy(tx_buf, frame, len);
	void *arg;
	if (sdio_slave_send_queue(tx_buf, len, tx_buf, pdMS_TO_TICKS(TX_WAIT_MS)) == ESP_OK &&
	    sdio_slave_send_get_finished(&arg, pdMS_TO_TICKS(TX_WAIT_MS)) == ESP_OK) {
		return true;
	}
	ESP_LOGW(TAG, "the host did not read a frame in %d ms, resetting the slave", TX_WAIT_MS);
	slave_recover();
	return false;
}

// ---- receive ----

// One frame from the host, joined from its buffers; false when none arrived within RX_POLL_MS or it did not fit.
// A packet longer than one buffer (a host that ignores the 1536 B buffer size) is read to its end and dropped.
static bool recv_frame(uint8_t *frame, size_t *len)
{
	size_t total = 0;
	bool overflow = false;
	for (;;) {
		sdio_slave_buf_handle_t h;
		esp_err_t const r = sdio_slave_recv_packet(&h, pdMS_TO_TICKS(total ? TX_WAIT_MS : RX_POLL_MS));
		if (r != ESP_OK && r != ESP_ERR_NOT_FINISHED) {
			return false; // nothing yet, or a mid-packet stall: the partial packet is dropped and the next call starts afresh
		}
		size_t n = 0;
		uint8_t const *src = sdio_slave_recv_get_buf(h, &n);
		if (src && total + n <= LR_MAX_FRAME) {
			memcpy(frame + total, src, n);
			total += n;
		} else {
			overflow = true;
		}
		sdio_slave_recv_load_buf(h);
		if (r == ESP_OK) {
			break;
		}
	}
	if (overflow) {
		ESP_LOGW(TAG, "dropped an oversize packet");
		return false;
	}
	// the host pads to whole blocks: the header's length field says where the frame ends
	size_t const flen = lr_frame_len(frame, total);
	*len = (flen && flen <= total) ? flen : total;
	return true;
}

static void link_task(void *arg)
{
	(void)arg;
	static uint8_t frame[LR_MAX_FRAME];
	for (;;) {
		size_t len = 0;
		if (recv_frame(frame, &len)) {
			ref_service_rx(&service, frame, len, now_ms());
		}
		ref_service_tick(&service, now_ms());
	}
}

// ---- start-up ----

static void radios_off(void)
{
	// The SX1262 stays in reset: GPIO1 low, level set before the pin becomes an output; gpio_reset_pin enables the pull-up first, so a short high pulse at start-up is possible (the SX1262 only needs low for the image life)
	gpio_reset_pin(SX1262_RESET);
	gpio_set_level(SX1262_RESET, 0);
	gpio_set_direction(SX1262_RESET, GPIO_MODE_OUTPUT);
}

static void slave_start(void)
{
	sdio_slave_config_t config = {
		.sending_mode = SDIO_SLAVE_SEND_PACKET,
		.send_queue_size = TX_QUEUE,
		.recv_buffer_size = LR_MAX_FRAME,
		.event_cb = NULL,
		.flags = SDIO_SLAVE_FLAG_HIGH_SPEED,
		.timing = SDIO_SLAVE_TIMING_PSEND_PSAMPLE, // the production image's setting
	};
	ESP_ERROR_CHECK(sdio_slave_initialize(&config));
	for (int i = 0; i < RX_BUFFERS; i++) {
		rx_handle[i] = sdio_slave_recv_register_buf(rx_buf[i]);
		assert(rx_handle[i]);
		ESP_ERROR_CHECK(sdio_slave_recv_load_buf(rx_handle[i]));
	}
	// the host reads the masked interrupt status: without this a new packet is never signalled (as esp_hosted does)
	sdio_slave_set_host_intena(SDIO_SLAVE_HOSTINT_SEND_NEW_PACKET | SDIO_SLAVE_HOSTINT_BIT0 | SDIO_SLAVE_HOSTINT_BIT1 |
				   SDIO_SLAVE_HOSTINT_BIT2 | SDIO_SLAVE_HOSTINT_BIT3 | SDIO_SLAVE_HOSTINT_BIT4 |
				   SDIO_SLAVE_HOSTINT_BIT5 | SDIO_SLAVE_HOSTINT_BIT6 | SDIO_SLAVE_HOSTINT_BIT7);
	ESP_ERROR_CHECK(sdio_slave_start());
}

void app_main(void)
{
	backlight_start(); // first: the screen is lit before anything else runs
	radios_off();

	esp_app_desc_t const *desc = esp_app_get_description();
	ref_config_t cfg = {
		.cfg = { .caps = (1u << LR_CH_CONTROL) | (1u << LR_CH_DIAG) | (1u << LR_CH_BACKLIGHT),
			 .max_frame = LR_MAX_FRAME, .window = 4, .credits = { 2, 2, 2, 0, 0, 0, 0 } },
		.chip = LINK_CHIP_C6,
		.host_loss_ms = HOST_LOSS_MS,
	};
	memcpy(&cfg.cfg.build_id, desc->app_elf_sha256, sizeof cfg.cfg.build_id);
	ref_ops_t const ops = { op_heap_free, op_heap_min, op_bl_set, op_bl_get, op_random, op_image_md5, op_tx, op_log };
	ref_service_init(&service, &cfg, &ops, NULL);

	slave_start();
	ESP_LOGI(TAG, "reference slave up: radios off, SX1262 in reset, caps 0x%02x", (unsigned)cfg.cfg.caps);
	xTaskCreate(link_task, "link", TASK_STACK, NULL, TASK_PRIORITY, NULL);
}
